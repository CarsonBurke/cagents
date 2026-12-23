#![cfg(feature = "ui")]

use std::ffi::OsStr;

use cagents::repository::{
    CancellationToken, PushOutcome, PushRequest, PushTarget, RemoteSideRef, ValidatedBranchName,
};
use cagents_window_store::StateStore;

#[allow(
    dead_code,
    reason = "this target uses only the successful-command fixture methods"
)]
#[path = "../../../tests/support/repository_git_fixture.rs"]
mod git_fixture;
use git_fixture::Fixture;

/// A configured slash name names the remote, while an unconfigured slash
/// argument must never fall through to Git's local-path interpretation (#835).
#[test]
fn configured_slash_remotes_support_publish_upstream_and_ref_lookup() {
    let Some(fixture) = Fixture::new() else {
        return;
    };
    fixture.write("a.txt", b"initial\n");
    fixture.git_in_work(&["add", "a.txt"]);
    let initial = fixture.commit("initial");
    let origin = fixture.origin();
    fixture.git_in_work(&[
        OsStr::new("remote"),
        OsStr::new("add"),
        OsStr::new("te/am"),
        origin.as_os_str(),
    ]);
    let service = fixture.service();
    let cancellation = CancellationToken::new();
    let branch = ValidatedBranchName::parse("main").unwrap();
    let first = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch: branch.clone(),
                target: PushTarget::SetUpstream {
                    remote: "te/am".into(),
                    remote_branch: branch.clone(),
                },
            },
            &cancellation,
        )
        .unwrap();
    assert!(matches!(first, PushOutcome::Pushed { oid, .. } if oid == initial));
    let upstream = service
        .upstream_push_target(&fixture.work(), &branch, &cancellation)
        .unwrap()
        .unwrap();
    assert_eq!(upstream.remote(), "te/am");
    fixture.write("a.txt", b"second\n");
    fixture.git_in_work(&["add", "a.txt"]);
    let second = fixture.commit("second");
    let pushed = service
        .push(
            &PushRequest {
                worktree: fixture.work(),
                branch,
                target: upstream,
            },
            &cancellation,
        )
        .unwrap();
    assert!(matches!(pushed, PushOutcome::Pushed { oid, .. } if oid == second));
    assert_eq!(
        service
            .remote_ref_oid(
                &fixture.work(),
                "te/am",
                &RemoteSideRef::parse("refs/heads/main").unwrap(),
                &cancellation,
            )
            .unwrap(),
        Some(second.clone())
    );
    fixture.run(
        &origin,
        &["update-ref", "refs/pull/1/head", second.as_str()],
    );
    let range = service
        .fetch_pull_request_range(
            &fixture.work(),
            &cagents::repository::PullRequestFetch {
                remote: "te/am".into(),
                number: 1,
                base_branch: ValidatedBranchName::parse("main").unwrap(),
                base: Some(initial),
                head: second.clone(),
            },
            &cancellation,
        )
        .unwrap();
    assert_eq!(range.head, second);
    let intent = service
        .resolve_worktree_request(
            &cagents::repository::WorktreeInput {
                repository: fixture.work(),
                input: "new-topic".into(),
                base: String::new(),
                managed_directory: "worktrees".into(),
                destination: String::new(),
                operation_id: cagents::model::OperationId::new(),
            },
            &cancellation,
        )
        .unwrap();
    assert_eq!(
        intent.base,
        cagents::repository::BaseRevision::remote_ref("refs/remotes/te/am/main").unwrap()
    );
    let store = StateStore::open(
        fixture.root.path().join("state.sqlite3"),
        cagents::model::BootId::new("slash-remote-test"),
    )
    .unwrap();
    let (progress, _receiver) = async_channel::bounded(8);
    let report = service.create_worktree_journaled(&store, &intent, 1, &cancellation, &progress);
    assert_eq!(
        report.state,
        cagents::repository::WorktreeOperationState::Created,
        "{}",
        report.detail
    );
    let created_head = fixture.run(&intent.destination, &["rev-parse", "HEAD"]);
    assert_eq!(
        String::from_utf8(created_head).unwrap().trim(),
        second.as_str()
    );
}
