//! Durable setup choices, independent of execution or UI state.

use super::*;

/// Exact configuration reviewed for one creation. Execution still reloads and
/// verifies this snapshot through `worktree_setup` before preparing commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSetupPlan {
    pub copy: Vec<String>,
    pub commands: Vec<String>,
    pub fingerprint: String,
}

impl WorktreeSetupPlan {
    pub fn requires_trust(&self) -> bool {
        !self.commands.is_empty()
    }
}

/// Retained intent is evidence for explicit recovery, never permission to
/// replay shell effects automatically after an uncertain result or restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreeSetupIntent {
    pub primary: Option<PathBuf>,
    pub plan: Option<WorktreeSetupPlan>,
    pub skip: bool,
    pub run_id: Option<OperationId>,
    pub copy_done: bool,
}

fn settled_setup_journal<S: WorktreeOperationStore>(
    operation: &PendingOperation,
) -> Result<WorktreeJournal, S::Error> {
    let creation_id = operation.id;
    let journal: WorktreeJournal = serde_json::from_value(operation.payload.clone())?;
    let paths = [
        &journal.common_dir,
        &journal.request.managed_root,
        &journal.request.destination,
    ];
    if operation.status != PendingOperationStatus::Applied
        || operation.entity_kind != "worktree_creation"
        || operation.action != "create"
        || journal.version != 1
        || journal.state != WorktreeOperationState::Created
        || !matches!(
            &journal.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        )
        || journal.request.operation_id != creation_id
        || journal.generation != operation.base_generation
        || operation.entity_id != journal_identity(&journal.common_dir, &journal.request)
        || journal.lease_path
            != journal
                .common_dir
                .join(format!("cagents-operation-{creation_id}.lease"))
        || !destination_within_managed_root(
            &journal.request.destination,
            &journal.request.managed_root,
        )
        || paths.iter().any(|path| {
            !path.is_absolute()
                || path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
        })
        || journal.base_oid.as_ref().is_none_or(|oid| !is_hex_oid(oid))
        || journal
            .existing_branch_oid
            .as_ref()
            .is_some_and(|oid| !is_hex_oid(oid))
        || !journal.effects_started
        || ValidatedBranchName::parse(journal.request.branch.as_str()).is_err()
        || journal.request.base.validate().is_err()
        || !journal.valid_pr_checkout_evidence()
    {
        return Err(WorktreeJournalViolation {
            check: "worktree creation {creation_id} is not a valid settled creation",
            message: format!("worktree creation {creation_id} is not a valid settled creation"),
        }
        .into());
    }
    Ok(journal)
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Read one settled creation without reconciling or executing effects.
    /// Missing rows return None; unsupported or identity-mismatched rows fail
    /// closed. Callers still verify current checkout identity before resuming.
    pub fn worktree_setup_creation<S: WorktreeOperationStore>(
        &self,
        store: &S,
        creation_id: OperationId,
    ) -> Result<Option<WorktreeOperationReport>, S::Error> {
        let Some(operation) = store.journaled_worktree_operation(creation_id)? else {
            return Ok(None);
        };
        let journal = settled_setup_journal::<S>(&operation)?;
        self.validate_created_pr_checkout(&journal)
            .map_err(|error| WorktreeJournalViolation {
                check: "created pull request checkout failed validation",
                message: error.to_string(),
            })?;
        Ok(Some(journal.report(operation.created_at_unix_ms)))
    }

    /// Update metadata on a settled creation without reconciling or executing
    /// any filesystem, Git or shell effects. The expected intent also rejects
    /// callbacks from an older setup run after an explicit resume.
    pub fn update_worktree_setup_intent<S: WorktreeOperationStore>(
        &self,
        store: &S,
        creation_id: OperationId,
        expected: Option<&WorktreeSetupIntent>,
        updated: WorktreeSetupIntent,
    ) -> Result<WorktreeOperationReport, S::Error> {
        let operation = store
            .journaled_worktree_operation(creation_id)?
            .ok_or_else(|| WorktreeJournalViolation {
                check: "worktree creation {creation_id} is missing",
                message: format!("worktree creation {creation_id} is missing"),
            })?;
        let mut journal = settled_setup_journal::<S>(&operation)?;
        self.validate_created_pr_checkout(&journal)
            .map_err(|error| WorktreeJournalViolation {
                check: "created pull request checkout failed validation",
                message: error.to_string(),
            })?;
        if journal.request.setup_intent.as_ref() != expected {
            return Err(WorktreeJournalViolation {
                check: "stale setup intent for worktree creation {creation_id}",
                message: format!("stale setup intent for worktree creation {creation_id}"),
            }
            .into());
        }
        journal.request.setup_intent = Some(updated);
        journal.persist(store, &operation.payload)?;
        Ok(journal.report(operation.created_at_unix_ms))
    }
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
}
