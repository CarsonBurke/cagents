//! The native-evidence fixture's offline forge, `tests/fixtures/fixture-gh.sh`,
//! must answer every read the sidebar, review-request poll and pull request
//! browser make in shapes these parsers accept. Its own contract suite compares
//! against copied strings; this runs the script through the real service.
//!
//! The calls mirror the app's GitHub entry points: `load_repository_github` and
//! `attached_worktree_pull_requests` in crates/cagents-ui/src/app.rs, `read` in
//! crates/cagents-host/src/host/work/forge.rs, `run_lookups` in
//! crates/cagents-host/src/host/work/conversations.rs, and the
//! `GitHubReviewApi` pages. When one of them
//! starts a new gh read, add it here and teach the forge to answer it.
use super::*;
use std::process::Command;

struct Forge {
    _root: tempfile::TempDir,
    gh: PathBuf,
    switch: PathBuf,
    seed: PathBuf,
    project: PathBuf,
}

fn forge() -> Forge {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".cagents-fixture-root"), "").unwrap();
    std::fs::create_dir_all(root.path().join("bin/lib")).unwrap();
    std::fs::write(
        root.path().join("bin/lib/fixture-home.sh"),
        include_str!("../../../../tests/fixtures/lib/fixture-home.sh"),
    )
    .unwrap();
    let gh = root.path().join("bin/gh");
    std::fs::create_dir_all(gh.parent().unwrap()).unwrap();
    // Embedded, not copied: a test built on the build host runs elsewhere.
    std::fs::write(
        &gh,
        format!(
            "{}\n{}",
            r#"#!/bin/sh
fixture_root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
export HOME="$fixture_root/home"
export XDG_CACHE_HOME="$fixture_root/cache""#,
            include_str!("../../../../tests/fixtures/fixture-gh.sh"),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let switch = root.path().join("home/.config/fixture-forge");
    std::fs::create_dir_all(switch.parent().unwrap()).unwrap();
    std::fs::write(&switch, "").unwrap();
    let project = root.path().join("project");
    std::fs::create_dir(&project).unwrap();
    for arguments in [
        &["init", "--quiet", "--initial-branch=main"][..],
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:Fixture-Owner/fixture-app.git",
        ],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
    Forge {
        seed: root.path().join("home/.config/fixture-forge-prs.json"),
        _root: root,
        gh,
        switch,
        project,
    }
}

#[test]
fn the_fixture_forge_reaches_ready_and_lists_nothing() {
    let forge = forge();
    let service = GitHubService::system(&forge.gh);
    let cancellation = CancellationToken::new();

    let key = service
        .resolve_repository(&forge.project, &[], &cancellation)
        .unwrap();
    assert_eq!(
        key,
        GitHubRepoKey::new("github.com", None, "Fixture-Owner", "fixture-app").unwrap()
    );
    let auth = service.auth_status(&key, &cancellation).unwrap();
    assert_eq!(auth.state, GhAuthState::Authenticated);
    assert_eq!(auth.login.as_deref(), Some("fixture"));

    for state in [PullRequestStateFilter::Open, PullRequestStateFilter::All] {
        let request = ListPullRequestsRequest {
            repository: key.clone(),
            state,
            limit: 30,
        };
        assert!(service.list(&request, &cancellation).unwrap().is_empty());
    }
    let authored = service
        .authored_pull_requests(&key, 50, 100, &cancellation)
        .unwrap();
    assert_eq!(authored.viewer, "fixture");
    assert!(authored.open.is_empty() && authored.all.is_empty());
    let head = "a".repeat(40);
    let branch = |head_repository: &GitHubRepoKey, branch: &str| BranchHead {
        head_repository: head_repository.clone(),
        branch: branch.into(),
        head_oid: head.clone(),
    };
    assert_eq!(
        service.resolve_branch_heads(&key, &[branch(&key, "main")], &cancellation),
        [BranchPullRequest::Missing]
    );

    let requests = service
        .review_request_page(&key, None, &cancellation)
        .unwrap();
    assert_eq!(requests.viewer.login, "fixture");
    assert!(requests.entries.is_empty() && requests.next_cursor.is_none());
    let api: &dyn GitHubReviewApi = &service;
    let page = api.pull_request_page(&key, None, &cancellation).unwrap();
    assert!(page.pull_requests.is_empty() && page.next_cursor.is_none());
    let found = api
        .search_pull_requests(&key, "fix", None, &cancellation)
        .unwrap();
    assert!(found.pull_requests.is_empty() && found.next_cursor.is_none());

    // A pull request the forge does not have is gh's not-found failure.
    let missing = PullRequestKey::new(key, 7).unwrap();
    assert!(service.view(&missing, &cancellation).is_err());
}

#[test]
fn without_its_switch_the_fixture_forge_refuses() {
    let forge = forge();
    std::fs::remove_file(&forge.switch).unwrap();
    let service = GitHubService::system(&forge.gh);
    let error = service
        .resolve_repository(&forge.project, &[], &CancellationToken::new())
        .unwrap_err();
    let GitHubError::Process(failure) = &error else {
        panic!("{error:?}");
    };
    assert_eq!(failure.stderr, b"gh: the fixture has no forge access\n");
}

#[test]
fn the_fixture_forge_answers_with_a_seeded_pull_request() {
    // The forge filters its seed with jq, as the fixture's documentation says.
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let forge = forge();
    let head = "b".repeat(40);
    let seed = serde_json::json!([{
        "id": "PR_kwDOFixture7",
        "number": 7,
        "title": "Teach the sidebar about avatars",
        "body": "",
        "state": "OPEN",
        "isDraft": false,
        "headRefName": "feature",
        "headRefOid": head,
        "headRepository": {"name": "fixture-app"},
        "headRepositoryOwner": {"login": "Fixture-Owner"},
        "baseRefName": "main",
        "author": {"login": "fixture"},
        "createdAt": "2026-11-01T00:00:00Z",
        "updatedAt": "2026-11-02T00:00:00Z",
        "url": "https://github.com/Fixture-Owner/fixture-app/pull/7",
        "labels": [],
    }]);
    std::fs::write(&forge.seed, seed.to_string()).unwrap();
    let service = GitHubService::system(&forge.gh);
    let cancellation = CancellationToken::new();
    let key = service
        .resolve_repository(&forge.project, &[], &cancellation)
        .unwrap();

    let request = ListPullRequestsRequest {
        repository: key.clone(),
        state: PullRequestStateFilter::Open,
        limit: 30,
    };
    let listed = service.list(&request, &cancellation).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Teach the sidebar about avatars");
    let (sidebar, _) = service.sidebar_pages(&key, 50, &cancellation).unwrap();
    assert_eq!(sidebar.len(), 1);
    assert_eq!(
        sidebar[0].head_repository_key(),
        listed[0].head_repository_key()
    );
    assert!(sidebar[0].check_summaries().is_empty());
    let mut seeded_checks = seed.clone();
    seeded_checks[0]["statusCheckRollup"] = serde_json::json!([
        {"__typename":"StatusContext","context":"ci","state":"FAILURE"}
    ]);
    std::fs::write(&forge.seed, seeded_checks.to_string()).unwrap();
    let (mut failing, history) = service.sidebar_pages(&key, 50, &cancellation).unwrap();
    service.list_failing_checks(&key, &mut failing, REFRESH_CHECKS_WAIT, &cancellation);
    assert_eq!(failing[0].check_summaries()[0].state.0, "FAILURE");
    assert!(history[0].check_summaries().is_empty());
    // A failing row lists its checks, less one a later run of it replaced.
    assert_eq!(failing[0].check_summaries()[0].name, "ci");
    let mut replaced = seed.clone();
    let run = |conclusion: &str, minute: u8| {
        let at = format!("2026-11-02T00:{minute:02}:00Z");
        serde_json::json!({"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
            "conclusion": conclusion, "startedAt": at, "completedAt": at,
            "workflowName": "CI", "event": "pull_request"})
    };
    replaced[0]["statusCheckRollup"] = serde_json::json!([run("CANCELLED", 1), run("SUCCESS", 5)]);
    std::fs::write(&forge.seed, replaced.to_string()).unwrap();
    let (mut passing, _) = service.sidebar_pages(&key, 50, &cancellation).unwrap();
    service.list_failing_checks(&key, &mut passing, REFRESH_CHECKS_WAIT, &cancellation);
    assert_eq!(
        passing[0].check_outcome(),
        Some(crate::work::CheckOutcome::Passing)
    );
    assert!(matches!(
        &passing[0].status_check_rollup.as_deref().unwrap()[0],
        PullRequestCheckRollup::CheckRun { event, .. } if event == "pull_request"
    ));
    std::fs::write(&forge.seed, seeded_checks.to_string()).unwrap();
    let authored = service
        .authored_pull_requests(&key, 50, 100, &cancellation)
        .unwrap();
    assert_eq!(authored.open.len(), 1);
    assert_eq!(authored.all.len(), 1);
    assert_eq!(authored.open[0].check_summaries()[0].state.0, "FAILURE");
    assert_eq!(authored.all[0].status_check_rollup, None);
    // A rollup longer than GitHub's hundred-check page is read to its end.
    let mut matrix = seed.clone();
    matrix[0]["statusCheckRollup"] = (0..230)
        .map(|index| {
            serde_json::json!({"__typename": "CheckRun", "name": format!("job {index}"),
                "status": "COMPLETED",
                "conclusion": if index == 170 { "FAILURE" } else { "SUCCESS" }})
        })
        .collect();
    std::fs::write(&forge.seed, matrix.to_string()).unwrap();
    let authored = service
        .authored_pull_requests(&key, 50, 100, &cancellation)
        .unwrap();
    let checks = authored.open[0].check_summaries();
    assert_eq!(checks.len(), 230);
    assert_eq!(checks[170].state.0, "FAILURE");
    assert_eq!(authored.open[0].status_check_count, Some(230));
    // Compared with that, the board gets the same, and a check that moved.
    let since = |known: &[PullRequest]| {
        service
            .authored_pull_requests_since(&key, 50, 100, known, &cancellation)
            .unwrap()
    };
    assert_eq!(since(&authored.open), authored);
    let mut rerun = matrix.clone();
    rerun[0]["statusCheckRollup"][170]["conclusion"] = "SUCCESS".into();
    std::fs::write(&forge.seed, rerun.to_string()).unwrap();
    let moved = since(&authored.open);
    assert_eq!(moved.open[0].check_summaries().len(), 230);
    assert_eq!(moved.open[0].check_summaries()[170].state.0, "SUCCESS");
    std::fs::write(&forge.seed, seeded_checks.to_string()).unwrap();

    // The board's probe is unchanged until a seed it covers changes.
    let probe = "repos/Fixture-Owner/fixture-app/issues?creator=fixture&state=all&sort=updated&direction=desc&per_page=20";
    let Revalidation::Modified {
        etag: Some(etag),
        date: Some(_),
        ..
    } = service
        .revalidate(&key, probe, None, &cancellation)
        .unwrap()
    else {
        panic!("the probe returns a validator");
    };
    assert_eq!(
        service
            .revalidate(&key, probe, Some(&etag), &cancellation)
            .unwrap(),
        Revalidation::NotModified
    );
    seeded_checks[0]["updatedAt"] = "2026-11-03T00:00:00Z".into();
    std::fs::write(&forge.seed, seeded_checks.to_string()).unwrap();
    assert!(matches!(
        service
            .revalidate(&key, probe, Some(&etag), &cancellation)
            .unwrap(),
        Revalidation::Modified {
            etag: Some(next), ..
        } if next != etag
    ));

    let viewed = service
        .view(&PullRequestKey::new(key.clone(), 7).unwrap(), &cancellation)
        .unwrap();
    assert_eq!(
        (viewed.number, viewed.head_ref_oid.as_str()),
        (7, head.as_str())
    );
    // Every attached checkout's lookup in one request: the seeded pull
    // request of the checkout's branch, none for another, and none for a
    // checkout whose remote is not the seed's head repository.
    let fork = GitHubRepoKey::new("github.com", None, "Someone", "fixture-app").unwrap();
    let branch = |head_repository: &GitHubRepoKey, branch: &str| BranchHead {
        head_repository: head_repository.clone(),
        branch: branch.into(),
        head_oid: head.clone(),
    };
    let answers = service.resolve_branch_heads(
        &key,
        &[
            branch(&key, "feature"),
            branch(&key, "other"),
            branch(&fork, "feature"),
        ],
        &cancellation,
    );
    let [
        BranchPullRequest::Found(attached),
        BranchPullRequest::Missing,
        BranchPullRequest::Missing,
    ] = &answers[..]
    else {
        panic!("{answers:?}");
    };
    assert_eq!(attached.number, 7);
    // A conversation's mentions by number in one request: the seeded pull
    // request, a seeded issue, and GitHub's NOT_FOUND for a number neither
    // has.
    std::fs::write(
        forge.seed.with_file_name("fixture-forge-issues.json"),
        serde_json::json!([{
            "number": 9, "title": "Crash on empty locale", "state": "CLOSED",
            "stateReason": "NOT_PLANNED", "updatedAt": "2026-11-04T00:00:00Z",
            "url": "https://github.com/Fixture-Owner/fixture-app/issues/9",
        }])
        .to_string(),
    )
    .unwrap();
    // Where each stands, with the pull request whose body would close it.
    let mut closing = seed.clone();
    closing[0]["body"] = "Closes #9".into();
    std::fs::write(&forge.seed, closing.to_string()).unwrap();
    let standing = service
        .issue_answers(&key, &[7, 8, 9], &cancellation)
        .unwrap()
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    assert_eq!(standing[0].status, issue_status::Status::Open);
    assert_eq!(standing[1].status, issue_status::Status::NotFound);
    assert_eq!(
        standing[2].status,
        issue_status::Status::Closed {
            closed_as: Some(crate::work::IssueState::NotPlanned)
        }
    );
    assert_eq!(standing[2].open_pull_requests[0].number, 7);
    // With checks, the same request lists each of them, however many.
    std::fs::write(&forge.seed, matrix.to_string()).unwrap();
    let (numbered, failure) =
        service.view_numbered_with_checks(&key, &[7, 8, 9], Duration::from_secs(30), &cancellation);
    assert!(failure.is_none(), "{failure:?}");
    let [
        Numbered::PullRequest(worked_on),
        Numbered::Missing,
        Numbered::Issue(_),
    ] = &numbered[..]
    else {
        panic!("{numbered:?}");
    };
    let checks = worked_on.check_summaries();
    assert_eq!(checks.len(), 230);
    assert_eq!(checks[170].state.0, "FAILURE");
    std::fs::write(&forge.seed, seeded_checks.to_string()).unwrap();
    let (numbered, failure) =
        service.view_numbered(&key, &[7, 8, 9], Duration::from_secs(30), &cancellation);
    assert!(failure.is_none(), "{failure:?}");
    let [
        Numbered::PullRequest(mentioned),
        Numbered::Missing,
        Numbered::Issue(issue),
    ] = &numbered[..]
    else {
        panic!("{numbered:?}");
    };
    assert_eq!(
        (issue.number, issue.state, issue.title.as_str()),
        (
            9,
            crate::work::IssueState::NotPlanned,
            "Crash on empty locale"
        )
    );
    assert_eq!(
        (
            mentioned.number,
            mentioned.check_summaries()[0].state.0.as_str()
        ),
        (7, "FAILURE")
    );
}

#[test]
fn the_fixture_forge_answers_pr_status_reads() {
    if Command::new("jq").arg("--version").output().is_err() {
        eprintln!("skipped: jq is not installed");
        return;
    }
    let forge = forge();
    let status_root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        status_root.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let head = "c".repeat(40);
    let seed = serde_json::json!([{
        "id": "PR_kwDOFixture7",
        "number": 7,
        "title": "Check PR status offline",
        "body": "",
        "state": "OPEN",
        "isDraft": false,
        "headRefName": "feature",
        "headRefOid": head,
        "headRepository": {"name": "fixture-app"},
        "headRepositoryOwner": {"login": "Fixture-Owner"},
        "baseRefName": "main",
        "author": {"login": "fixture"},
        "createdAt": "2026-11-01T00:00:00Z",
        "updatedAt": "2026-11-02T00:00:00Z",
        "url": "https://github.com/Fixture-Owner/fixture-app/pull/7",
        "labels": [],
    }]);
    let service = GitHubService::system(&forge.gh);
    let cancellation = CancellationToken::new();
    let key = service
        .resolve_repository(&forge.project, &[], &cancellation)
        .unwrap();
    let pr_key = PullRequestKey::new(key.clone(), 7).unwrap();

    // A seeded PR without checks reports a complete empty rollup.
    std::fs::write(&forge.seed, seed.to_string()).unwrap();
    let no_checks = pr_status::read_with_gh(
        status_root.path(),
        "fixture-no-checks",
        &pr_key,
        &forge.gh,
        &cancellation,
    )
    .unwrap();
    assert_eq!(no_checks.outcome, "succeeded");
    assert_eq!(no_checks.source, "network");
    let no_checks_snapshot = no_checks.snapshot.as_ref().unwrap();
    assert_eq!(no_checks_snapshot.pull_request.number, 7);
    assert_eq!(no_checks_snapshot.pull_request.head_ref_oid, head);
    assert_eq!(no_checks_snapshot.pull_request.mergeable, "MERGEABLE");
    assert_eq!(
        no_checks_snapshot
            .pull_request
            .merge_state_status
            .as_deref(),
        Some("CLEAN")
    );
    assert_eq!(no_checks_snapshot.checks_state, None);
    assert!(no_checks_snapshot.checks_complete);
    assert!(no_checks_snapshot.checks.is_empty());
    assert_eq!(no_checks_snapshot.primary_cost, Some(1));
    assert_eq!(no_checks_snapshot.transport, pr_status::Transport::Graphql);

    // A failing check context surfaces with its state and UNSTABLE merge state.
    let mut failing = seed.clone();
    failing[0]["statusCheckRollup"] = serde_json::json!([
        {"__typename": "StatusContext", "context": "ci", "state": "FAILURE"}
    ]);
    std::fs::write(&forge.seed, failing.to_string()).unwrap();
    let report = pr_status::read_with_gh(
        status_root.path(),
        "fixture-failing",
        &pr_key,
        &forge.gh,
        &cancellation,
    )
    .unwrap();
    assert_eq!(report.outcome, "succeeded");
    let snapshot = report.snapshot.as_ref().unwrap();
    assert_eq!(snapshot.checks_state.as_deref(), Some("FAILURE"));
    assert_eq!(snapshot.checks_passed, 0);
    assert_eq!(snapshot.checks.len(), 1);
    assert_eq!(snapshot.checks[0]["context"], "ci");
    assert_eq!(
        snapshot.pull_request.merge_state_status.as_deref(),
        Some("UNSTABLE")
    );

    // A cancelled check replaced by a later passing run resolves to SUCCESS.
    let mut replaced = seed;
    let run = |conclusion: &str, minute: u8| {
        let at = format!("2026-11-02T00:{minute:02}:00Z");
        serde_json::json!({"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
            "conclusion": conclusion, "startedAt": at, "completedAt": at,
            "workflowName": "CI", "event": "pull_request"})
    };
    replaced[0]["statusCheckRollup"] = serde_json::json!([run("CANCELLED", 1), run("SUCCESS", 5)]);
    std::fs::write(&forge.seed, replaced.to_string()).unwrap();
    let passing = pr_status::read_with_gh(
        status_root.path(),
        "fixture-replaced",
        &pr_key,
        &forge.gh,
        &cancellation,
    )
    .unwrap();
    assert_eq!(passing.outcome, "succeeded");
    let passing_snapshot = passing.snapshot.as_ref().unwrap();
    assert_eq!(passing_snapshot.checks_state.as_deref(), Some("SUCCESS"));
    assert_eq!(passing_snapshot.checks_passed, 1);
    assert!(passing_snapshot.checks.is_empty());

    // A missing PR fails with GitHub's NOT_FOUND message and a retry deadline.
    let missing_key = PullRequestKey::new(key, 8).unwrap();
    let missing = pr_status::read_with_gh(
        status_root.path(),
        "fixture-missing",
        &missing_key,
        &forge.gh,
        &cancellation,
    )
    .unwrap();
    assert_eq!(missing.outcome, "failed");
    assert!(missing.snapshot.is_none());
    assert!(
        missing.error.as_deref().is_some_and(
            |error| error.contains("Could not resolve to a PullRequest with the number of 8.")
        ),
        "{:?}",
        missing.error
    );
    assert!(missing.retry_at.is_some());
}

#[test]
fn the_fixture_forge_answers_a_pull_request_s_activity() {
    let forge = forge();
    std::fs::write(
        &forge.seed,
        serde_json::json!([{
            "id":"PR_7","number":7,"title":"Talked about","body":"Closes #9","state":"OPEN","isDraft":false,
            "headRefName":"talk","headRefOid":"a".repeat(40),"baseRefName":"main","baseRefOid":"b".repeat(40),
            "headRepository":{"name":"fixture-app"},"headRepositoryOwner":{"login":"Fixture-Owner"},
            "updatedAt":"2026-10-13T00:00:00Z","url":"https://github.com/Fixture-Owner/fixture-app/pull/7",
            "labels":[{"name":"bug","color":"d73a4a"}],"fixtureReviewFiles":[],"fixtureUnlistedChecks":3,
            "statusCheckRollup":[{"__typename":"StatusContext","context":"deploy","state":"PENDING",
                "targetUrl":null,"createdAt":"2026-10-13T00:00:00Z"}],
            "fixtureComments":[{"id":"IC_1","author":{"login":"ann"},"body":"Why?",
                "createdAt":"2026-10-13T01:00:00Z","url":"https://github.com/Fixture-Owner/fixture-app/pull/7#c"}]
        }])
        .to_string(),
    )
    .unwrap();
    let service = GitHubService::system(&forge.gh);
    let repository =
        GitHubRepoKey::new("github.com", None, "Fixture-Owner", "fixture-app").unwrap();
    let key = PullRequestKey::new(repository, 7).unwrap();
    let activity = service
        .pull_request_activity(&key, &CancellationToken::new())
        .unwrap();
    assert_eq!(activity.labels[0].name, "bug");
    assert_eq!(activity.checks[0].name, "deploy");
    assert_eq!(activity.unlisted_checks, 3);
    assert_eq!(activity.entries[0].by.as_deref(), Some("ann"));
}

#[test]
fn the_fixture_forge_answers_for_issues() {
    let forge = forge();
    let url = "https://github.com/Fixture-Owner/fixture-app/issues/9";
    std::fs::write(
        forge.seed.with_file_name("fixture-forge-issues.json"),
        serde_json::json!([{
            "number":9,"title":"It breaks","body":"Steps","state":"OPEN","url":url,
            "updatedAt":"2026-10-13T00:00:00Z","author":{"login":"ann"}
        }])
        .to_string(),
    )
    .unwrap();
    let service = GitHubService::system(&forge.gh);
    let repository =
        GitHubRepoKey::new("github.com", None, "Fixture-Owner", "fixture-app").unwrap();
    let cancellation = CancellationToken::new();
    let page = |open, search: &str| {
        service
            .issue_page(&repository, open, search, None, &cancellation)
            .unwrap()
            .issues
            .len()
    };
    assert_eq!((page(true, ""), page(false, "")), (1, 0));
    assert_eq!((page(true, "breaks"), page(true, "@ben")), (1, 0));

    let read = || {
        service
            .issue(&repository, 9, &cancellation)
            .unwrap()
            .unwrap()
    };
    let id = read().id;
    let commented = service
        .add_comment(&repository, &id, "On it.", &cancellation)
        .unwrap();
    assert!(matches!(commented, ReviewMutationOutcome::Applied(())));
    let closed = service
        .set_issue_state(
            &repository,
            &id,
            crate::work::IssueState::NotPlanned,
            &cancellation,
        )
        .unwrap();
    assert!(matches!(closed, ReviewMutationOutcome::Applied(())));
    let issue = read();
    assert_eq!(issue.issue.state, crate::work::IssueState::NotPlanned);
    assert_eq!(issue.entries.len(), 2);
    assert_eq!((page(true, ""), page(false, "")), (0, 1));
}

#[test]
fn the_fixture_forge_loses_what_became_of_a_pull_request() {
    let forge = forge();
    let service = GitHubService::system(&forge.gh);
    let request = |head: &str| CreatePullRequestRequest {
        repository: GitHubRepoKey::new("github.com", None, "Fixture-Owner", "fixture-app").unwrap(),
        base: "main".into(),
        head: head.into(),
        title: "Start faster".into(),
        body: "One.\nTwo.\n".into(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    let create = |head: &str, lost: &str| {
        std::fs::write(forge.seed.with_file_name("fixture-forge-create-lost"), lost).unwrap();
        // A failed read here backs off no other test's.
        polling::with_scope("fixture-create-lost", || {
            service
                .create(&request(head), &CancellationToken::new())
                .unwrap()
        })
    };
    let made = create("kept", "made\n");
    assert!(
        matches!(made, PullRequestCreationOutcome::Created { .. }),
        "{made:?}"
    );
    let never = create("lost", "");
    assert!(
        matches!(
            never,
            PullRequestCreationOutcome::NotCreated { existing: None, .. }
        ),
        "{never:?}"
    );
    let unread = create("unread", "made unread");
    assert!(
        matches!(unread, PullRequestCreationOutcome::OutcomeUnknown { .. }),
        "{unread:?}"
    );
}
