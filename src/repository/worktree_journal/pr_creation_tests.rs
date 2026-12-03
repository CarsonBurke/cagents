//! The new-checkout path through durable creation and restart.

use super::*;
use crate::{
    github::GitHubRepoKey,
    repository::{
        WorktreeInput,
        pr_checkout::tests::{Fixture, git_text, run_git},
        test_fixture::isolated_fixture_case,
    },
};
use std::os::unix::fs::PermissionsExt;

fn creation_request(
    fixture: &Fixture,
    track: bool,
) -> (CreateWorktreeRequest, PrWorktreeCreationConsent, StateStore) {
    let root = fixture.temporary.path().join("managed");
    if track {
        run_git(&fixture.root, &["config", "push.default", "upstream"]);
    }
    let consent = PrWorktreeCreationConsent::new(
        GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
        ValidatedBranchName::parse("feature").unwrap(),
        fixture.original.clone(),
        "origin".into(),
        track,
    )
    .unwrap();
    let request = CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        repository: fixture.root.clone(),
        managed_root: root.clone(),
        managed_ignore_root: None,
        destination: root.join("reviewed"),
        branch: ValidatedBranchName::parse("reviewed").unwrap(),
        base: if track {
            BaseRevision::remote_ref("refs/remotes/origin/feature").unwrap()
        } else {
            BaseRevision::object_id(fixture.original.as_str()).unwrap()
        },
        track,
        replaces_missing: false,
        operation_id: OperationId::new(),
        setup_intent: Some(WorktreeSetupIntent::default()),
    };
    let store = StateStore::open(
        fixture.temporary.path().join("creation.sqlite3"),
        crate::model::BootId::new("pr-creation-fixture"),
    )
    .unwrap();
    (request, consent, store)
}

fn create_reviewed(
    fixture: &Fixture,
    request: &CreateWorktreeRequest,
    consent: &PrWorktreeCreationConsent,
    store: &StateStore,
) -> WorktreeOperationReport {
    let (progress, _receiver) = async_channel::bounded(8);
    fixture.service.create_worktree_journaled_for_pr(
        store,
        request,
        consent,
        7,
        &CancellationToken::new(),
        &progress,
    )
}

#[test]
fn new_pr_creation_keeps_exact_reviewed_commit_tracking_and_setup_on_restart() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_keeps_exact_reviewed_commit_tracking_and_setup_on_restart"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, track);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(
            matches!(&report.outcome, Some(WorktreeCreationOutcome::Created {worktree, ..}) if worktree.head_oid.as_deref() == Some(fixture.original.as_str()))
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        let upstream = fixture
            .service
            .pr_values(
                &request.destination,
                "branch.reviewed.remote",
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            upstream,
            if track {
                vec!["origin".to_owned()]
            } else {
                vec![]
            }
        );
        let saved = store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap();
        let journal: WorktreeJournal = serde_json::from_value(saved.payload.clone()).unwrap();
        assert_eq!(journal.pr_checkout.as_ref(), Some(&consent));
        assert_eq!(journal.request.setup_intent, request.setup_intent);
        assert!(journal.valid_pr_checkout_evidence());
        let reloaded = fixture
            .service
            .rehydrate_worktree_operations(&store)
            .unwrap();
        assert_eq!(reloaded[0].state, WorktreeOperationState::Created);
        assert!(matches!(
            reloaded[0].outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            fixture
                .service
                .worktree_setup_creation(&store, request.operation_id)
                .unwrap()
                .unwrap()
                .state,
            WorktreeOperationState::Created
        );
        // Removing the optional consent keeps the old v1 JSON shape readable.
        let mut legacy = saved.payload;
        legacy.as_object_mut().unwrap().remove("pr_checkout");
        let legacy: WorktreeJournal = serde_json::from_value(legacy).unwrap();
        assert!(legacy.pr_checkout.is_none());
        assert!(
            !serde_json::to_value(legacy)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("pr_checkout")
        );
    }
}

#[test]
fn new_pr_creation_refuses_remote_advance_before_any_worktree_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_remote_advance_before_any_worktree_effect"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, track);
        let advanced =
            fixture.advance(|producer| fs::write(producer.join("file"), "new PR head\n").unwrap());
        assert_ne!(advanced, fixture.original);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::NotCreated { .. })
        ));
        assert!(!request.managed_root.exists());
        assert!(
            fixture
                .service
                .resolve_optional_revision(
                    &fixture.root,
                    "refs/heads/reviewed",
                    &CancellationToken::new(),
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::NotCreated
        );
    }
}

#[test]
fn new_pr_creation_refuses_unmounted_local_ahead_without_implicit_preserve() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_unmounted_local_ahead_without_implicit_preserve"
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, true);
    run_git(&fixture.root, &["switch", "-c", "reviewed"]);
    fs::write(fixture.root.join("file"), "local work\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local ahead"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    run_git(&fixture.root, &["switch", "feature"]);
    fixture.intercept(|command| {
        assert!(
            !command.arguments.iter().any(|arg| arg == "fetch"),
            "local history refusal precedes fetch"
        )
    });
    let report = create_reviewed(&fixture, &request, &consent, &store);
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(
        report.detail.contains("existing local branch"),
        "{}",
        report.detail
    );
    assert!(!request.managed_root.exists());
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "refs/heads/reviewed"]),
        local
    );
}

#[test]
fn new_pr_creation_retains_unknown_after_delayed_source_change() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_retains_unknown_after_delayed_source_change"
    )) {
        return;
    }
    for phase in ["fetch", "unlock"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        let root = fixture.root.clone();
        let mut swapped = false;
        fixture.intercept(move |command| {
            if !swapped && command.arguments.iter().any(|arg| arg == phase) {
                swapped = true;
                if phase == "fetch" {
                    assert!(
                        command
                            .environment
                            .values()
                            .any(|value| value == "https://fixture.invalid/owner/repo.git")
                    );
                }
                run_git(
                    &root,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "https://fixture.invalid/other/repo.git",
                    ],
                );
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            git_text(&fixture.root, &["config", "remote.origin.url"]),
            "https://fixture.invalid/other/repo.git"
        );
        let saved = store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap();
        let journal: WorktreeJournal = serde_json::from_value(saved.payload).unwrap();
        assert_eq!(journal.pr_checkout, Some(consent));
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::OutcomeUnknown
        );
    }
}

#[test]
fn new_pr_creation_restart_rejects_changed_source_head_and_forged_consent() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_restart_rejects_changed_source_head_and_forged_consent"
    )) {
        return;
    }
    for change in ["source", "head", "payload"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        assert_eq!(
            create_reviewed(&fixture, &request, &consent, &store).state,
            WorktreeOperationState::Created
        );
        match change {
            "source" => {
                run_git(
                    &fixture.root,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "https://fixture.invalid/other/repo.git",
                    ],
                );
            }
            "head" => {
                fs::write(
                    request.destination.join("file"),
                    "changed after completion\n",
                )
                .unwrap();
                run_git(&request.destination, &["commit", "-qam", "later work"]);
            }
            _ => {
                let saved = store
                    .journaled_worktree_operation(request.operation_id)
                    .unwrap()
                    .unwrap();
                let mut changed = saved.payload.clone();
                changed["pr_checkout"]["expected_head"] = serde_json::json!("f".repeat(40));
                store
                    .update_operation(
                        request.operation_id,
                        &saved.payload,
                        &changed,
                        PendingOperationStatus::Applied,
                    )
                    .unwrap();
            }
        }
        let before = git_text(&request.destination, &["rev-parse", "HEAD"]);
        let report = fixture
            .service
            .rehydrate_worktree_operations(&store)
            .unwrap()
            .remove(0);
        assert!(
            !matches!(
                report.outcome,
                Some(WorktreeCreationOutcome::Created { .. })
            ),
            "{change}: {report:?}"
        );
        assert_eq!(
            report.state,
            if change == "payload" {
                WorktreeOperationState::MalformedPayload
            } else {
                WorktreeOperationState::OutcomeUnknown
            }
        );
        assert!(
            fixture
                .service
                .worktree_setup_creation(&store, request.operation_id)
                .is_err()
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            before
        );
    }
}

#[test]
fn new_pr_creation_reuses_only_an_exact_matching_unmounted_read_only_branch() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_reuses_only_an_exact_matching_unmounted_read_only_branch"
    )) {
        return;
    }
    for resolve in [false, true] {
        let fixture = Fixture::new(false);
        let (mut request, consent, store) = creation_request(&fixture, false);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if resolve {
            let input = WorktreeInput {
                repository: fixture.root.clone(),
                input: "reviewed".into(),
                base: fixture.original.as_str().into(),
                managed_directory: request.managed_root.to_str().unwrap().into(),
                destination: request.destination.to_str().unwrap().into(),
                operation_id: request.operation_id,
            };
            assert!(
                fixture
                    .service
                    .resolve_worktree_request(&input, &CancellationToken::new())
                    .is_err()
            );
            let resolved = fixture
                .service
                .resolve_worktree_request_for_pr(&input, &consent, &CancellationToken::new())
                .unwrap();
            assert_eq!(
                resolved.base,
                BaseRevision::LocalBranch(request.branch.clone())
            );
            assert!(!resolved.track);
            request.base = resolved.base;
        }
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert!(
            fixture
                .service
                .pr_values(
                    &request.destination,
                    "branch.reviewed.remote",
                    &CancellationToken::new()
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::Created
        );
    }

    // A tag with the output branch's full spelling is not an existing local
    // branch, even when it points at precisely the reviewed PR commit.
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, false);
    let decoy = "refs/tags/refs/heads/reviewed";
    run_git(
        &fixture.root,
        &["update-ref", decoy, fixture.original.as_str()],
    );
    let input = WorktreeInput {
        repository: fixture.root.clone(),
        input: "reviewed".into(),
        base: fixture.original.as_str().into(),
        managed_directory: request.managed_root.to_str().unwrap().into(),
        destination: request.destination.to_str().unwrap().into(),
        operation_id: request.operation_id,
    };
    let resolved = fixture
        .service
        .resolve_worktree_request_for_pr(&input, &consent, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        resolved.base,
        BaseRevision::object_id(fixture.original.as_str()).unwrap(),
        "the absent output branch must remain new reviewed-commit intent"
    );
    assert!(!resolved.track);
    let report = create_reviewed(&fixture, &resolved, &consent, &store);
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        git_text(&resolved.destination, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(
            &fixture.root,
            &["show-ref", "--verify", "--hash", "--", decoy]
        ),
        fixture.original.as_str(),
        "creating the real output branch must preserve the decoy tag"
    );
}

#[test]
fn new_pr_creation_preserves_tracking_and_refuses_late_read_only_upstream() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_preserves_tracking_and_refuses_late_read_only_upstream"
    )) {
        return;
    }
    for phase in ["before", "fetch", "unlock", "worktree"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, false);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if phase == "worktree" {
            run_git(
                &fixture.root,
                &["config", "extensions.worktreeConfig", "true"],
            );
        }
        let configure = move |root: &Path| {
            if phase == "worktree" {
                run_git(
                    root,
                    &["config", "--worktree", "branch.reviewed.remote", "origin"],
                );
                run_git(
                    root,
                    &[
                        "config",
                        "--worktree",
                        "branch.reviewed.merge",
                        "refs/heads/feature",
                    ],
                );
            } else {
                run_git(root, &["config", "branch.reviewed.remote", "origin"]);
                run_git(
                    root,
                    &["config", "branch.reviewed.merge", "refs/heads/feature"],
                );
            }
        };
        if phase == "before" {
            configure(&fixture.root);
        }
        let scope = if phase == "worktree" {
            request.destination.clone()
        } else {
            fixture.root.clone()
        };
        let root = scope.clone();
        let gate = if phase == "worktree" { "unlock" } else { phase };
        let mut changed = false;
        fixture.intercept(move |command| {
            if phase == "before" {
                assert!(!command.arguments.iter().any(|arg| arg == "fetch"));
            } else if !changed && command.arguments.iter().any(|arg| arg == gate) {
                changed = true;
                configure(&root);
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            if phase == "before" {
                WorktreeOperationState::NotCreated
            } else {
                WorktreeOperationState::OutcomeUnknown
            },
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&scope, &["config", "branch.reviewed.remote"]),
            "origin"
        );
        assert_eq!(
            git_text(&scope, &["config", "branch.reviewed.merge"]),
            "refs/heads/feature"
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "refs/heads/reviewed"]),
            fixture.original.as_str()
        );
        if phase == "before" {
            assert!(!request.managed_root.exists());
        } else {
            assert_eq!(
                git_text(&request.destination, &["rev-parse", "HEAD"]),
                fixture.original.as_str()
            );
            assert!(!matches!(
                fixture
                    .service
                    .rehydrate_worktree_operations(&store)
                    .unwrap()[0]
                    .outcome,
                Some(WorktreeCreationOutcome::Created { .. })
            ));
        }
    }
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, true);
    run_git(
        &fixture.root,
        &["branch", "reviewed", fixture.original.as_str()],
    );
    run_git(
        &fixture.root,
        &["config", "branch.reviewed.remote", "origin"],
    );
    run_git(
        &fixture.root,
        &["config", "branch.reviewed.merge", "refs/heads/other"],
    );
    let report = create_reviewed(&fixture, &request, &consent, &store);
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "branch.reviewed.merge"]),
        "refs/heads/other"
    );
    assert!(!request.managed_root.exists());
}

#[test]
fn new_pr_creation_preserves_writable_upstream_selected_after_fetch_or_by_hook() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_preserves_writable_upstream_selected_after_fetch_or_by_hook"
    )) {
        return;
    }
    for phase in ["fetch", "post-checkout"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if phase == "post-checkout" {
            let config = fixture.root.join(".git/config");
            let quoted = format!("'{}'", config.to_str().unwrap().replace('\'', "'\\''"));
            let hook = fixture.root.join(".git/hooks/post-checkout");
            fs::write(&hook, format!("#!/bin/sh\ncat >> {quoted} <<'CAGENTS_UPSTREAM'\n[branch \"reviewed\"]\nremote = origin\nmerge = refs/heads/other\nCAGENTS_UPSTREAM\n")).unwrap();
            fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let root = fixture.root.clone();
        let mut changed = false;
        fixture.intercept(move |command| {
            assert!(
                !command
                    .arguments
                    .iter()
                    .any(|arg| arg.as_encoded_bytes().starts_with(b"--set-upstream-to=")),
                "a differing user upstream must never be rewritten"
            );
            if phase == "fetch" && !changed && command.arguments.iter().any(|arg| arg == "fetch") {
                changed = true;
                run_git(&root, &["config", "branch.reviewed.remote", "origin"]);
                run_git(
                    &root,
                    &["config", "branch.reviewed.merge", "refs/heads/other"],
                );
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            git_text(&request.destination, &["config", "branch.reviewed.merge"]),
            "refs/heads/other"
        );
        assert_eq!(
            git_text(&request.destination, &["config", "branch.reviewed.remote"]),
            "origin"
        );
        assert!(!matches!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
    }
}

#[test]
fn new_pr_creation_refuses_redirected_or_broad_push_policy() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_redirected_or_broad_push_policy"
    )) {
        return;
    }
    for (key, value) in [
        ("branch.reviewed.pushremote", "other"),
        ("remote.pushdefault", "other"),
        ("remote.origin.push", "refs/heads/reviewed:refs/heads/main"),
        ("push.default", "matching"),
        ("push.default", "simple"),
    ] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        run_git(&fixture.root, &["config", key, value]);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{key}: {report:?}"
        );
        assert!(!request.managed_root.exists());
        assert_eq!(git_text(&fixture.root, &["config", key]), value);
        assert!(
            fixture
                .service
                .resolve_optional_revision(
                    &fixture.root,
                    "refs/heads/reviewed",
                    &CancellationToken::new(),
                )
                .unwrap()
                .is_none()
        );
    }
    for phase in ["fetch", "unlock"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        let root = fixture.root.clone();
        let mut changed = false;
        fixture.intercept(move |command| {
            if !changed && command.arguments.iter().any(|arg| arg == phase) {
                changed = true;
                run_git(&root, &["config", "branch.reviewed.pushremote", "other"]);
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(
                &request.destination,
                &["config", "branch.reviewed.pushremote"]
            ),
            "other"
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert!(!matches!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
    }
}
