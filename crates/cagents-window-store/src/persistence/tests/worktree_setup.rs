use std::path::Path;

use crate::model::{BootId, OperationId};
use crate::repository::{
    BaseRevision, CreateWorktreeRequest, RepositoryService, ValidatedBranchName,
    WorktreeOperationState, WorktreeSetupIntent, WorktreeSetupPlan, mark_worktree_setup_handled,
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
        skip: false,
        handled: Some(false),
    }
}

fn seed(store: &StateStore, operation: &PendingOperation, status: PendingOperationStatus) {
    store.begin_operation(operation).unwrap();
    if status != PendingOperationStatus::Pending {
        store.resolve_operation(operation.id, status).unwrap();
    }
}

fn payload(store: &StateStore, id: OperationId) -> serde_json::Value {
    store
        .journaled_worktree_operation(id)
        .unwrap()
        .unwrap()
        .payload
}

#[test]
fn a_setup_marked_as_handled_stays_so_and_nothing_else_changes() {
    let root = crate::test_fixture::tempdir().unwrap();
    let path = root.path().join("state.sqlite");
    let mut request = request(root.path());
    request.setup_intent = Some(intent(&request));
    let mut operation = settled_setup_creation_fixture(&request);
    // Reconciliation can settle a checkout after the creating process
    // died before recording its successful command return.
    operation.payload["checkout_completed"] = serde_json::json!(false);
    let store = StateStore::open(&path, BootId::new("setup-intent")).unwrap();
    seed(&store, &operation, PendingOperationStatus::Applied);
    mark_worktree_setup_handled(&store, request.operation_id).unwrap();
    drop(store);

    let reopened = StateStore::open(path, BootId::new("setup-intent-restart")).unwrap();
    let mut expected = operation.payload;
    expected["request"]["setup_intent"]["handled"] = serde_json::json!(true);
    assert_eq!(payload(&reopened, request.operation_id), expected);
    let read = RepositoryService::system("must-not-execute-git")
        .recorded_worktree_creation(&reopened, request.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(read.state, WorktreeOperationState::Created);
    assert_eq!(read.created_at_unix_ms, 42);
    assert_eq!(
        read.request.unwrap().setup_intent.unwrap().handled,
        Some(true)
    );
    // Its worktree may be deleted, and its row with it.
    mark_worktree_setup_handled(&reopened, OperationId::new()).unwrap();
}

#[test]
fn rows_without_a_mark_unsettled_or_malformed_are_left_as_they_are() {
    let root = crate::test_fixture::tempdir().unwrap();
    let store = StateStore::open(
        root.path().join("state.sqlite"),
        BootId::new("setup-intent"),
    )
    .unwrap();
    for case in ["older", "unsettled", "malformed"] {
        let mut request = request(root.path());
        request.destination = request.managed_root.join(case);
        request.setup_intent = Some(intent(&request));
        if case == "older" {
            request.setup_intent.as_mut().unwrap().handled = None;
        }
        let mut operation = settled_setup_creation_fixture(&request);
        let mut status = PendingOperationStatus::Applied;
        if case == "unsettled" {
            operation.payload["state"] =
                serde_json::to_value(WorktreeOperationState::OutcomeUnknown).unwrap();
            operation.payload["outcome"] = serde_json::Value::Null;
            status = PendingOperationStatus::Pending;
        }
        if case == "malformed" {
            operation.payload["lease_path"] = serde_json::json!("/unrelated/lease");
        }
        seed(&store, &operation, status);
        mark_worktree_setup_handled(&store, request.operation_id).unwrap();
        assert_eq!(
            payload(&store, request.operation_id),
            operation.payload,
            "{case}"
        );
        assert_eq!(
            RepositoryService::system("must-not-execute-git")
                .recorded_worktree_creation(&store, request.operation_id)
                .is_err(),
            case == "malformed"
        );
    }
}
