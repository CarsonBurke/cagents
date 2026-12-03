use std::path::Path;

use crate::model::{BootId, OperationId};
use crate::repository::{
    BaseRevision, CreateWorktreeRequest, RepositoryService, ValidatedBranchName,
    WorktreeOperationState, WorktreeSetupIntent, WorktreeSetupPlan,
    test_fixture::settled_setup_creation_fixture,
};

use super::{PendingOperation, PendingOperationStatus, StateStore};

fn request(root: &Path) -> CreateWorktreeRequest {
    CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        replaces_missing: false,
        repository: root.join("repo"),
        managed_root: root.join("managed"),
        managed_ignore_root: None,
        destination: root.join("managed/topic"),
        branch: ValidatedBranchName::parse("topic").unwrap(),
        base: BaseRevision::object_id("a".repeat(40)).unwrap(),
        track: false,
        operation_id: OperationId::new(),
        setup_intent: None,
    }
}

fn intent(request: &CreateWorktreeRequest) -> WorktreeSetupIntent {
    WorktreeSetupIntent {
        primary: Some(request.repository.clone()),
        plan: Some(WorktreeSetupPlan {
            copy: vec![".env".into()],
            commands: vec!["printf setup".into()],
            fingerprint: "b".repeat(64),
        }),
        run_id: Some(OperationId::new()),
        ..Default::default()
    }
}

fn seed(store: &StateStore, operation: &PendingOperation, status: PendingOperationStatus) {
    store.begin_operation(operation).unwrap();
    if status != PendingOperationStatus::Pending {
        store.resolve_operation(operation.id, status).unwrap();
    }
}

#[test]
fn setup_progress_survives_reopen_without_executing_or_recreating_the_worktree() {
    let root = crate::test_fixture::tempdir().unwrap();
    let path = root.path().join("state.sqlite");
    let mut request = request(root.path());
    let first = intent(&request);
    request.setup_intent = Some(first.clone());
    let mut operation = settled_setup_creation_fixture(&request);
    // Reconciliation can settle a checkout after the creating process
    // died before recording its successful command return.
    operation.payload["checkout_completed"] = serde_json::json!(false);
    let store = StateStore::open(&path, BootId::new("setup-intent")).unwrap();
    seed(&store, &operation, PendingOperationStatus::Applied);
    let mut copied = first.clone();
    copied.copy_done = true;
    let report = RepositoryService::system("must-not-execute-git")
        .update_worktree_setup_intent(&store, request.operation_id, Some(&first), copied.clone())
        .unwrap();
    assert_eq!(report.request.unwrap().setup_intent, Some(copied.clone()));
    assert_eq!(report.state, WorktreeOperationState::Created);
    assert_eq!(report.created_at_unix_ms, 42);
    assert_eq!(report.detail, "Created");
    drop(store);
    let reopened = StateStore::open(path, BootId::new("setup-intent-restart")).unwrap();
    let row = reopened
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap();
    let saved =
        serde_json::from_value::<CreateWorktreeRequest>(row.payload["request"].clone()).unwrap();
    assert_eq!(saved.setup_intent, Some(copied.clone()));
    assert_eq!(row.status, PendingOperationStatus::Applied);
    let service = RepositoryService::system("must-not-execute-git");
    let before = reopened
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap()
        .payload;
    let read = service
        .worktree_setup_creation(&reopened, request.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(read.request.unwrap().setup_intent, Some(copied));
    assert_eq!(read.state, WorktreeOperationState::Created);
    assert_eq!(read.created_at_unix_ms, 42);
    assert_eq!(
        reopened
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap()
            .payload,
        before
    );
    assert!(!request.destination.exists());
}

#[test]
fn stale_callbacks_cannot_overwrite_resumed_run_or_add_intent_to_unsettled_rows() {
    let root = crate::test_fixture::tempdir().unwrap();
    let store = StateStore::open(
        root.path().join("state.sqlite"),
        BootId::new("setup-intent"),
    )
    .unwrap();
    let service = RepositoryService::system("must-not-execute-git");
    let request = request(root.path());
    let original = intent(&request);
    let operation = settled_setup_creation_fixture(&request);
    seed(&store, &operation, PendingOperationStatus::Applied);
    service
        .update_worktree_setup_intent(&store, request.operation_id, None, original.clone())
        .unwrap();
    let mut resumed = original.clone();
    resumed.run_id = Some(OperationId::new());
    service
        .update_worktree_setup_intent(
            &store,
            request.operation_id,
            Some(&original),
            resumed.clone(),
        )
        .unwrap();
    let mut stale = original.clone();
    stale.copy_done = true;
    assert!(
        service
            .update_worktree_setup_intent(&store, request.operation_id, Some(&original), stale)
            .unwrap_err()
            .to_string()
            .contains("stale setup intent")
    );
    let row = store
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_value::<CreateWorktreeRequest>(row.payload["request"].clone())
            .unwrap()
            .setup_intent,
        Some(resumed)
    );
    let mut pending_request = request.clone();
    pending_request.operation_id = OperationId::new();
    pending_request.destination = pending_request.managed_root.join("other");
    let mut pending = settled_setup_creation_fixture(&pending_request);
    pending.payload["state"] =
        serde_json::to_value(WorktreeOperationState::OutcomeUnknown).unwrap();
    pending.payload["outcome"] = serde_json::Value::Null;
    seed(&store, &pending, PendingOperationStatus::Pending);
    assert!(
        service
            .update_worktree_setup_intent(&store, pending.id, None, original)
            .is_err()
    );
}

#[test]
fn malformed_settled_journals_are_not_rewritten() {
    let root = crate::test_fixture::tempdir().unwrap();
    let store = StateStore::open(
        root.path().join("state.sqlite"),
        BootId::new("setup-intent"),
    )
    .unwrap();
    let request = request(root.path());
    let operation = settled_setup_creation_fixture(&request);
    seed(&store, &operation, PendingOperationStatus::Applied);
    let prior = operation.payload;
    let mut malformed = prior.clone();
    malformed["lease_path"] = serde_json::json!("/unrelated/lease");
    store
        .update_operation(
            request.operation_id,
            &prior,
            &malformed,
            PendingOperationStatus::Applied,
        )
        .unwrap();
    assert!(
        RepositoryService::system("must-not-execute-git")
            .update_worktree_setup_intent(&store, request.operation_id, None, intent(&request))
            .is_err()
    );
    assert_eq!(
        store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap()
            .payload,
        malformed
    );
    assert!(
        store
            .journaled_worktree_operation(OperationId::new())
            .unwrap()
            .is_none()
    );
    let service = RepositoryService::system("must-not-execute-git");
    assert!(
        service
            .worktree_setup_creation(&store, request.operation_id)
            .is_err()
    );
    assert!(
        service
            .worktree_setup_creation(&store, OperationId::new())
            .unwrap()
            .is_none()
    );
}
