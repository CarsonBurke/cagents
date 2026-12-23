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
    let (failing, history) = service.sidebar_pages(&key, 50, &cancellation).unwrap();
    assert_eq!(failing[0].check_summaries()[0].state.0, "FAILURE");
    assert!(history[0].check_summaries().is_empty());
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

/// The composer's Issues reads every open issue, a page at a time, and which
/// of them an open pull request already takes.
#[test]
fn the_fixture_forge_lists_open_issues_page_by_page() {
    let forge = forge();
    let service = GitHubService::system(&forge.gh);
    let cancellation = CancellationToken::new();
    let key = GitHubRepoKey::new("github.com", None, "Fixture-Owner", "fixture-app").unwrap();
    let none = service.open_issue_page(&key, None, &cancellation).unwrap();
    assert_eq!((none.issues.len(), none.next_cursor), (0, None));

    let url = |kind: &str, number: u64| {
        format!("https://github.com/Fixture-Owner/fixture-app/{kind}/{number}")
    };
    let pull_request = |number: u64, state: &str| {
        serde_json::json!({
            "number": number, "title": "Read the locale", "state": state,
            "url": url("pull", number), "updatedAt": "2026-11-04T00:00:00Z",
            "headRefName": format!("fix-{number}"), "baseRefName": "main",
            "headRepositoryOwner": {"login": "Fixture-Owner"},
            "headRepository": {"name": "fixture-app"},
            "author": {"login": "ada-example"},
        })
    };
    std::fs::write(
        &forge.seed,
        serde_json::json!([pull_request(900, "OPEN"), pull_request(901, "MERGED")]).to_string(),
    )
    .unwrap();
    let issue = |number: u64| {
        let mut issue = serde_json::json!({
            "number": number, "title": format!("Issue {number}"), "url": url("issues", number),
            "state": "OPEN", "updatedAt": "2026-11-04T00:00:00Z",
        });
        match number {
            250 => issue["labels"] = serde_json::json!(["bug", "mobile"]),
            249 => issue["fixtureTakenBy"] = 900.into(),
            248 => issue["fixtureTakenBy"] = 901.into(),
            247 => issue["state"] = "CLOSED".into(),
            _ => {}
        }
        issue
    };
    let issues: Vec<_> = (1..=250).rev().map(issue).collect();
    std::fs::write(
        forge.seed.with_file_name("fixture-forge-issues.json"),
        serde_json::Value::from(issues).to_string(),
    )
    .unwrap();

    let mut read = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let page = service
            .open_issue_page(&key, cursor.as_deref(), &cancellation)
            .unwrap();
        pages += 1;
        read.extend(page.issues);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!((pages, read.len()), (3, 249));
    assert_eq!(
        read[0],
        OpenIssue {
            number: 250,
            title: "Issue 250".into(),
            url: url("issues", 250),
            labels: vec!["bug".into(), "mobile".into()],
            taken_by: None,
        }
    );
    let taken = read[1].taken_by.as_ref().unwrap();
    assert_eq!(
        (taken.number, taken.author.as_deref()),
        (900, Some("ada-example"))
    );
    assert_eq!(
        read[2].taken_by, None,
        "a merged pull request takes nothing"
    );
    assert_eq!(read[3].number, 246, "a closed issue isn't listed");
}
