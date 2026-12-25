//! Durable setup choices, independent of execution or UI state.

use super::*;

pub use crate::worktree_setup::SetupPlan as WorktreeSetupPlan;

/// Retained intent is evidence for explicit recovery, never permission to
/// replay shell effects automatically after an uncertain result or restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSetupIntent {
    pub primary: Option<PathBuf>,
    pub plan: Option<WorktreeSetupPlan>,
    pub skip: bool,
    /// Whether a window has begun the setup, or the person declined it. Absent
    /// in what versions before this one recorded, which can't say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handled: Option<bool>,
}

impl WorktreeOperationReport {
    /// Whether the folder at the created worktree's path is the one this
    /// creation made, rather than gone or made again since. None where the
    /// filesystem doesn't say when a folder was made. An outcome other than
    /// Created names no folder.
    pub fn folder_stands(&self) -> Option<bool> {
        let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &self.outcome else {
            return None;
        };
        match fs::metadata(&worktree.path) {
            Ok(metadata) => {
                worktree_birth_time(&metadata).map(|born| worktree.created_at_unix_ms == Some(born))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }
}

/// Records that the setup of what `creation` made was handed over, or that the
/// person won't have it, so that a restart doesn't offer it again. It changes
/// nothing else, and leaves a row alone that isn't a settled creation or
/// carries no mark.
pub fn mark_worktree_setup_handled<S: WorktreeOperationStore>(
    store: &S,
    creation: OperationId,
) -> Result<(), S::Error> {
    let Some(operation) = store.journaled_worktree_operation(creation)? else {
        return Ok(());
    };
    let Some(mut journal) = WorktreeJournal::decode(&operation) else {
        return Ok(());
    };
    if journal.state != WorktreeOperationState::Created {
        return Ok(());
    }
    let Some(intent) = journal
        .request
        .setup_intent
        .as_mut()
        .filter(|intent| intent.handled == Some(false))
    else {
        return Ok(());
    };
    intent.handled = Some(true);
    journal.persist(store, &operation.payload).map(drop)
}

/// Encodes a settled worktree creation for the window store's setup tests.
#[cfg(feature = "test-support")]
pub fn settled_setup_creation_fixture(request: &CreateWorktreeRequest) -> PendingOperation {
    let common_dir = request.repository.join(".git");
    let journal = WorktreeJournal {
        version: 1,
        generation: 7,
        state: WorktreeOperationState::Created,
        lease_path: common_dir.join(format!("cagents-operation-{}.lease", request.operation_id)),
        lease_identity: None,
        effects_started: true,
        checkout_completed: true,
        base_oid: Some("a".repeat(40)),
        existing_branch_oid: None,
        pr_checkout: None,
        admin_dir: Some(common_dir.join("worktrees/topic")),
        outcome: Some(WorktreeCreationOutcome::Created {
            worktree: WorktreeRecord {
                id: WorktreeId::new(),
                path: request.destination.clone(),
                created_at_unix_ms: None,
                head_oid: Some("a".repeat(40)),
                branch: Some(request.branch.full_ref()),
                detached: false,
                bare: false,
                lock: WorktreeLock::default(),
                prunable_reason: None,
            },
            warnings: Vec::new(),
        }),
        warnings: Vec::new(),
        detail: "Created".into(),
        request: request.clone(),
        common_dir,
    };
    PendingOperation {
        id: request.operation_id,
        entity_kind: "worktree_creation".into(),
        entity_id: journal_identity(&journal.common_dir, request),
        action: "create".into(),
        base_generation: journal.generation,
        payload: serde_json::to_value(journal).unwrap(),
        status: PendingOperationStatus::Pending,
        created_at_unix_ms: 42,
        updated_at_unix_ms: 42,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn old_requests_and_intents_deserialize_without_setup_fields() {
        let mut value = serde_json::to_value(request(Path::new("/fixture"))).unwrap();
        value.as_object_mut().unwrap().remove("setup_intent");
        assert!(
            serde_json::from_value::<CreateWorktreeRequest>(value)
                .unwrap()
                .setup_intent
                .is_none()
        );
        assert_eq!(
            serde_json::from_str::<WorktreeSetupIntent>("{}").unwrap(),
            WorktreeSetupIntent::default()
        );
    }

    /// A worktree made again at the same path is another creation's, or none's.
    #[test]
    fn a_creation_knows_the_folder_it_made_from_a_later_one() {
        let directory = tempfile::tempdir().unwrap();
        let request = CreateWorktreeRequest {
            destination: directory.path().join("topic"),
            ..request(directory.path())
        };
        let report = |created_at_unix_ms| WorktreeOperationReport {
            operation_id: request.operation_id,
            generation: 1,
            request: Some(request.clone()),
            state: WorktreeOperationState::Created,
            outcome: Some(WorktreeCreationOutcome::Created {
                worktree: WorktreeRecord {
                    id: WorktreeId::new(),
                    path: request.destination.clone(),
                    created_at_unix_ms,
                    head_oid: None,
                    branch: None,
                    detached: false,
                    bare: false,
                    lock: WorktreeLock::default(),
                    prunable_reason: None,
                },
                warnings: Vec::new(),
            }),
            detail: String::new(),
            created_at_unix_ms: 1,
        };
        assert_eq!(report(Some(1)).folder_stands(), Some(false), "gone");
        fs::create_dir(&request.destination).unwrap();
        let born = worktree_birth_time(&fs::metadata(&request.destination).unwrap());
        assert_eq!(report(born).folder_stands(), born.map(|_| true));
        assert_eq!(report(Some(1)).folder_stands(), born.map(|_| false));
    }

    /// Another version may open the journal next, or have written it.
    #[test]
    fn a_setup_mark_is_absent_unless_recorded_and_older_fields_are_ignored() {
        let unmarked = serde_json::to_value(WorktreeSetupIntent::default()).unwrap();
        assert!(!unmarked.as_object().unwrap().contains_key("handled"));
        let older = serde_json::json!({
            "primary": "/repo", "plan": null, "skip": true,
            "run_id": null, "copy_done": false,
        });
        assert_eq!(
            serde_json::from_value::<WorktreeSetupIntent>(older).unwrap(),
            WorktreeSetupIntent {
                primary: Some("/repo".into()),
                skip: true,
                ..Default::default()
            }
        );
    }
}
