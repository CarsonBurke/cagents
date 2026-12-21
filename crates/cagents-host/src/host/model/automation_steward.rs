//! Durable candidate-steward firing support in the workspace registry:
//! compact receipts preserved across history pruning (`automation_steward_receipts`)
//! so pruned attempts never relaunch, plus per-firing `target_override` so a
//! steward automation executes in the candidate's verified checkout.

#[cfg(test)]
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use uuid::Uuid;

#[cfg(test)]
use super::Registry;
use crate::automations::builtin;
#[cfg(test)]
use crate::{
    automations::{Firing, FiringState},
    model::AgentId,
};

pub(super) const STEWARD_OCCURRENCE_PREFIX: &str = "steward:";

pub(super) fn occurrence_key(attempt: Uuid) -> String {
    format!("{STEWARD_OCCURRENCE_PREFIX}{attempt}")
}

/// Compact receipt preserved when `history::prune()` deletes a settled
/// candidate-steward firing, proving the attempt already ran so crash
/// reconciliation never launches a duplicate run after history expires.
/// Opened to `pub(crate)` in `#8259` PR 2 when the daemon steward consumer lands.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StewardReceipt {
    pub(crate) automation: Uuid,
    pub(crate) attempt: Uuid,
    pub(crate) revision: u64,
    pub(crate) firing: Uuid,
    pub(crate) state: FiringState,
    pub(crate) agent: Option<AgentId>,
    pub(crate) run: Option<Uuid>,
    pub(crate) finished_ms: Option<u64>,
    pub(crate) diagnostic: Option<String>,
}

/// Result of reconciling a candidate steward attempt against `Registry`.
/// Opened to `pub(crate)` in `#8259` PR 2 when the daemon steward consumer lands.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StewardLookup {
    Live(Box<Firing>),
    Retired(StewardReceipt),
    Absent,
}

/// Schema 65: adds `automation_firings.target_override` and the compact
/// `automation_steward_receipts` table.
pub(super) fn migrate(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute_batch(
        "ALTER TABLE automation_firings ADD COLUMN target_override TEXT;
         CREATE TABLE automation_steward_receipts (
             automation TEXT NOT NULL REFERENCES automations(id),
             attempt TEXT NOT NULL,
             revision INTEGER NOT NULL,
             firing TEXT NOT NULL,
             state TEXT NOT NULL,
             agent TEXT,
             run TEXT,
             finished_ms INTEGER,
             diagnostic TEXT,
             PRIMARY KEY(automation, attempt)
         ) STRICT, WITHOUT ROWID;",
    )
    .map_err(|error| error.to_string())
}

/// Undoes [`migrate`] for an older daemon that knows no candidate-steward
/// trigger: drops receipts and `target_override`, rewrites `Trigger::CandidateSteward`
/// firings as `Manual { request: attempt }`, and soft-deletes `When::CandidateSteward`
/// automations with the inert `NEVER` schedule.
pub(super) fn downgrade(tx: &Transaction<'_>) -> Result<(), String> {
    let key = builtin::CANDIDATE_STEWARD;
    let steward = |column: &str, path: &str| {
        format!(
            "json_valid({column}) AND json_type({column}, '{path}.candidate_steward') = 'object'"
        )
    };
    let mut batch = format!(
        "DROP TABLE automation_steward_receipts;
         ALTER TABLE automation_firings DROP COLUMN target_override;
         UPDATE automation_firings SET record = json_set(json_remove(record, '$.trigger'),
             '$.trigger', json_object('manual', json_object('request',
                 json_extract(record, '$.trigger.candidate_steward.attempt'))))
             WHERE json_valid(record)
               AND json_type(record, '$.trigger.candidate_steward') IS NOT NULL;
         UPDATE automations SET enabled = 0, next_due_ms = NULL, active_firing = NULL,
             deleted_ms = COALESCE(deleted_ms, updated_ms),
             record = json_set(record, '$.enabled', json('false'), '$.next', NULL,
                 '$.active_firing', NULL),
             summary = CASE WHEN json_valid(summary) THEN json_set(summary,
                 '$.enabled', json('false'), '$.next', NULL, '$.active_firing', NULL)
                 ELSE summary END
             WHERE {};
         UPDATE automations SET summary = json_remove(summary, '$.event')
             WHERE json_valid(summary)
               AND json_type(summary, '$.event.candidate_steward') IS NOT NULL;
         UPDATE automations SET builtin = NULL WHERE builtin = '{key}';
         UPDATE automations SET summary = json_remove(summary, '$.builtin')
             WHERE json_valid(summary) AND json_extract(summary, '$.builtin.key') = '{key}';
         DELETE FROM automation_builtins_added WHERE key = '{key}';",
        steward("record", "$.definition"),
    );
    for (table, column, path) in super::automations::DEFINITIONS {
        batch.push_str(&format!(
            "UPDATE {table} SET {column} = json_remove(json_set({column}, '{path}.schedule',
                 json('{never}')), '{path}.candidate_steward')
                 WHERE {};
             UPDATE {table} SET {column} = json_remove({column}, '{path}.builtin')
                 WHERE json_valid({column})
                   AND json_extract({column}, '{path}.builtin.key') = '{key}';",
            steward(column, path),
            never = super::automations::NEVER,
        ));
    }
    tx.execute_batch(&batch).map_err(|error| error.to_string())
}

/// Preserves compact receipts for any candidate-steward firings about to be
/// deleted by `history::prune()`.
pub(super) fn archive_pruned(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "INSERT INTO automation_steward_receipts(
             automation, attempt, revision, firing, state, agent, run, finished_ms, diagnostic
         )
         SELECT
             automation,
             substr(occurrence_key, 9),
             revision,
             id,
             state,
             json_extract(record, '$.agent'),
             json_extract(record, '$.run'),
             json_extract(record, '$.finished_ms'),
             json_extract(record, '$.diagnostic')
         FROM automation_firings
         WHERE occurrence_key LIKE 'steward:%'
           AND id IN (SELECT id FROM automation_history_prune)
         ON CONFLICT(automation, attempt) DO NOTHING",
        [],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

/// Refuses re-claiming an attempt whose firing was already pruned into
/// `automation_steward_receipts`.
pub(super) fn require_unretired_key(
    db: &Connection,
    automation: Uuid,
    key: &str,
    revision: u64,
) -> Result<(), String> {
    let Some(attempt) = key.strip_prefix(STEWARD_OCCURRENCE_PREFIX) else {
        return Ok(());
    };
    let retired: Option<u64> = db
        .query_row(
            "SELECT revision FROM automation_steward_receipts WHERE automation=?1 AND attempt=?2",
            params![automation.to_string(), attempt],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some(previous) = retired {
        if previous != revision {
            return Err(
                "This steward attempt ID already belongs to another automation revision".into(),
            );
        }
        return Err("This steward attempt was already recorded; its detailed history expired and it will not run again. Retry as a new attempt only for an intentional new run".into());
    }
    Ok(())
}

#[cfg(test)]
impl Registry {
    /// Looks up a candidate steward attempt across both live `automation_firings`
    /// and pruned `automation_steward_receipts`.
    pub(crate) fn steward_firing_or_receipt(
        &self,
        automation: Uuid,
        attempt: Uuid,
    ) -> Result<StewardLookup, String> {
        let key = occurrence_key(attempt);
        let live: Option<String> = self
            .db
            .query_row(
                "SELECT record FROM automation_firings WHERE automation=?1 AND occurrence_key=?2",
                params![automation.to_string(), key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        if let Some(record) = live {
            let firing: Firing =
                serde_json::from_str(&record).map_err(|error| error.to_string())?;
            return Ok(StewardLookup::Live(Box::new(firing)));
        }
        let receipt = self
            .db
            .query_row(
                "SELECT revision, firing, state, agent, run, finished_ms, diagnostic
                 FROM automation_steward_receipts
                 WHERE automation=?1 AND attempt=?2",
                params![automation.to_string(), attempt.to_string()],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<u64>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(|error| error.to_string())?;
        let Some((revision, firing, state, agent, run, finished_ms, diagnostic)) = receipt else {
            return Ok(StewardLookup::Absent);
        };
        let firing = Uuid::parse_str(&firing).map_err(|error| error.to_string())?;
        let state: FiringState = serde_json::from_str(&state).map_err(|error| error.to_string())?;
        let agent = agent
            .map(|raw| Uuid::parse_str(&raw).map(AgentId::from))
            .transpose()
            .map_err(|error| error.to_string())?;
        let run = run
            .map(|raw| Uuid::parse_str(&raw))
            .transpose()
            .map_err(|error| error.to_string())?;
        Ok(StewardLookup::Retired(StewardReceipt {
            automation,
            attempt,
            revision,
            firing,
            state,
            agent,
            run,
            finished_ms,
            diagnostic,
        }))
    }

    /// Reads the per-firing verified checkout override recorded when a
    /// candidate steward firing was claimed, if any.
    pub(crate) fn firing_target_override(&self, firing: Uuid) -> Result<Option<PathBuf>, String> {
        let raw: Option<String> = self
            .db
            .query_row(
                "SELECT target_override FROM automation_firings WHERE id=?1",
                [firing.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .flatten();
        Ok(raw.map(PathBuf::from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Spec, State as RunState, Surface, Target, Update},
        automations::{
            Definition, PromptScope, Schedule, SchedulePattern, SessionMode, Trigger, Visibility,
            When,
        },
        candidates::StewardMode,
        model::ProjectKind,
        workspace_model::ModelEdit,
    };

    fn identity() -> crate::automations::DirectoryIdentity {
        crate::automations::DirectoryIdentity {
            device: 1,
            inode: 1,
        }
    }

    fn fixture() -> (Registry, tempfile::TempDir, Target) {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let directory = tempfile::tempdir_in(parent).unwrap();
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let repository = directory.path().to_owned();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "Steward fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let target = Target {
            repository: repository.clone(),
            directory: repository,
            placement: None,
        };
        (registry, directory, target)
    }

    fn steward_definition(target: Target) -> Definition {
        builtin::default(builtin::CANDIDATE_STEWARD, target).unwrap()
    }

    fn finish_succeeded(
        registry: &mut Registry,
        claimed: &super::super::automations::Claimed,
        finished_ms: u64,
    ) -> (AgentId, Uuid) {
        let accepted = claimed
            .accepted
            .as_ref()
            .expect("steward claim without precheck creates an accepted run");
        let started = registry
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "steward-turn".into(),
                },
                finished_ms.saturating_sub(1),
            )
            .unwrap();
        registry
            .update_agent_run(
                accepted.run.id,
                started.revision,
                Update::Finished {
                    state: RunState::Succeeded,
                    result: Default::default(),
                },
                finished_ms,
            )
            .unwrap();
        let done = registry
            .reconcile_automation_run(accepted.run.id, finished_ms)
            .unwrap()
            .unwrap();
        assert_eq!(done.state, FiringState::Succeeded);
        let agent = registry.agent(accepted.agent.id).unwrap();
        let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
        registry
            .finish_automation_release(claimed.firing.id, &closed, finished_ms + 1)
            .unwrap();
        (accepted.agent.id, accepted.run.id.into())
    }

    #[test]
    fn steward_claim_stores_target_override_archives_receipt_on_prune_and_fences_replay() {
        let (mut registry, directory, target) = fixture();
        let auto = registry
            .create_automation(steward_definition(target), 100, identity())
            .unwrap();
        let auto = registry
            .set_event_automation_enabled(auto.id, auto.revision, true, true, 101)
            .unwrap();

        let candidate = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let trigger = Trigger::CandidateSteward {
            attempt,
            candidate,
            mode: StewardMode::Merge,
        };
        let checkout = directory.path().join("candidate-worktree");

        // Steward claim requires an explicit verified checkout override.
        assert!(
            registry
                .claim_automation(
                    auto.id,
                    auto.execution_revision,
                    None,
                    trigger.clone(),
                    None,
                    false,
                    Some("steward input"),
                    110,
                )
                .is_err()
        );

        let claimed = registry
            .claim_automation_with_target(
                auto.id,
                auto.execution_revision,
                None,
                trigger.clone(),
                None,
                false,
                Some("steward input"),
                Some(&checkout),
                110,
            )
            .unwrap();
        assert!(claimed.created);
        assert_eq!(
            registry.firing_target_override(claimed.firing.id).unwrap(),
            Some(checkout.clone())
        );
        assert_eq!(
            claimed
                .accepted
                .as_ref()
                .expect("steward claim creates an accepted agent")
                .agent
                .spec
                .target
                .directory,
            checkout
        );

        // Idempotent re-claim with the same attempt returns the existing live firing.
        let retry_claim = registry
            .claim_automation_with_target(
                auto.id,
                auto.execution_revision,
                None,
                trigger.clone(),
                None,
                false,
                Some("steward input"),
                Some(&checkout),
                111,
            )
            .unwrap();
        assert!(!retry_claim.created);
        assert_eq!(retry_claim.firing.id, claimed.firing.id);

        // Live lookup resolves the firing before pruning.
        assert!(matches!(
            registry.steward_firing_or_receipt(auto.id, attempt).unwrap(),
            StewardLookup::Live(ref firing) if firing.id == claimed.firing.id
        ));

        // A second distinct attempt while active is refused (waits) rather than skipped.
        let second_attempt = Uuid::new_v4();
        assert!(
            registry
                .claim_automation_with_target(
                    auto.id,
                    auto.execution_revision,
                    None,
                    Trigger::CandidateSteward {
                        attempt: second_attempt,
                        candidate: Uuid::new_v4(),
                        mode: StewardMode::Soft,
                    },
                    None,
                    false,
                    None,
                    Some(&checkout),
                    112,
                )
                .is_err()
        );

        // Settle the first firing through the real run + release lifecycle,
        // settle a second failed-start firing with a diagnostic, and add one
        // more firing before pruning with limit = 1.
        let (first_agent, first_run) = finish_succeeded(&mut registry, &claimed, 120);

        let failed_attempt = Uuid::new_v4();
        let failed = registry
            .claim_automation_with_target(
                auto.id,
                auto.execution_revision,
                None,
                Trigger::CandidateSteward {
                    attempt: failed_attempt,
                    candidate: Uuid::new_v4(),
                    mode: StewardMode::Soft,
                },
                None,
                false,
                None,
                Some(&checkout),
                130,
            )
            .unwrap();
        registry
            .fail_automation_start(failed.firing.id, "Checkout drifted".into(), 135, false)
            .unwrap();

        let latest = registry
            .claim_automation_with_target(
                auto.id,
                auto.execution_revision,
                None,
                Trigger::CandidateSteward {
                    attempt: Uuid::new_v4(),
                    candidate: Uuid::new_v4(),
                    mode: StewardMode::Soft,
                },
                None,
                false,
                None,
                Some(&checkout),
                140,
            )
            .unwrap();
        finish_succeeded(&mut registry, &latest, 145);

        registry
            .prune_automation_history(Some(auto.id), 200, 1)
            .unwrap();

        // First firing was pruned, yet compact receipt survives with agent/run/finished_ms
        // and blocks replay.
        let lookup = registry
            .steward_firing_or_receipt(auto.id, attempt)
            .unwrap();
        match lookup {
            StewardLookup::Retired(receipt) => {
                assert_eq!(receipt.automation, auto.id);
                assert_eq!(receipt.attempt, attempt);
                assert_eq!(receipt.revision, auto.execution_revision);
                assert_eq!(receipt.firing, claimed.firing.id);
                assert_eq!(receipt.state, FiringState::Succeeded);
                assert_eq!(receipt.agent, Some(first_agent));
                assert_eq!(receipt.run, Some(first_run));
                assert_eq!(receipt.finished_ms, Some(120));
                assert_eq!(receipt.diagnostic, None);
            }
            other => panic!("expected Retired receipt after pruning, got {other:?}"),
        }
        // Failed firing's diagnostic also survives pruning.
        match registry
            .steward_firing_or_receipt(auto.id, failed_attempt)
            .unwrap()
        {
            StewardLookup::Retired(receipt) => {
                assert_eq!(receipt.firing, failed.firing.id);
                assert_eq!(receipt.state, FiringState::Failed);
                assert_eq!(receipt.diagnostic.as_deref(), Some("Checkout drifted"));
            }
            other => panic!("expected Retired failed receipt after pruning, got {other:?}"),
        }
        let replay = registry.claim_automation_with_target(
            auto.id,
            auto.execution_revision,
            None,
            trigger,
            None,
            false,
            None,
            Some(&checkout),
            210,
        );
        assert!(
            replay.is_err(),
            "pruned steward attempt must never be claimed again"
        );
    }

    #[test]
    fn schema_65_downgrade_drops_steward_receipts_and_rewrites_steward_automations() {
        let (mut registry, directory, target) = fixture();
        let scheduled = registry
            .create_automation(
                Definition {
                    name: "Daily check".into(),
                    prompt: "Check".into(),
                    agent: Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: target.clone(),
                        surface: Surface::Chat,
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    },
                    when: When::Schedule(Schedule {
                        pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                        timezone: "UTC".into(),
                    }),
                    builtin: None,
                    visibility: Some(Visibility::Headless),
                    session_mode: SessionMode::Fresh,
                    reuse_minutes: None,
                    precheck: None,
                },
                100,
                identity(),
            )
            .unwrap();
        let steward = registry
            .create_automation(steward_definition(target), 105, identity())
            .unwrap();
        let steward = registry
            .set_event_automation_enabled(steward.id, steward.revision, true, true, 106)
            .unwrap();
        let attempt = Uuid::new_v4();
        let firing = registry
            .claim_automation_with_target(
                steward.id,
                steward.execution_revision,
                None,
                Trigger::CandidateSteward {
                    attempt,
                    candidate: Uuid::new_v4(),
                    mode: StewardMode::Soft,
                },
                None,
                false,
                None,
                Some(directory.path()),
                110,
            )
            .unwrap()
            .firing;
        drop(registry);

        let path = directory.path().join("model.sqlite3");
        let older = super::super::AUTOMATION_STEWARD_SCHEMA - 1;
        assert_eq!(
            Registry::downgrade_at(&path, older).unwrap(),
            Some(super::super::SCHEMA_VERSION)
        );
        let db = super::super::schema::open_readonly(&path).unwrap();
        let json = |sql: &str, id: Uuid| -> serde_json::Value {
            let record: String = db
                .query_row(sql, [id.to_string()], |row| row.get(0))
                .unwrap();
            serde_json::from_str(&record).unwrap()
        };
        let removed = json("SELECT record FROM automations WHERE id=?1", steward.id);
        assert_eq!(removed["enabled"], false);
        assert!(removed["definition"]["schedule"].is_object());
        assert!(removed["definition"].get("candidate_steward").is_none());
        assert!(removed["definition"].get("builtin").is_none());
        let history = json(
            "SELECT record FROM automation_firings WHERE id=?1",
            firing.id,
        );
        assert_eq!(history["trigger"]["manual"]["request"], attempt.to_string());
        let table_exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='automation_steward_receipts')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!table_exists);
        drop(db);

        // Re-upgrading keeps the scheduled automation intact and keeps steward soft-deleted.
        let registry = Registry::at(&path).unwrap();
        assert_eq!(
            registry.automation(scheduled.id).unwrap().definition,
            scheduled.definition
        );
        assert!(registry.automation(steward.id).is_err());
        assert_eq!(
            PromptScope::Project,
            When::CandidateSteward {
                scope: PromptScope::Project
            }
            .scope()
            .unwrap()
        );
    }
}
