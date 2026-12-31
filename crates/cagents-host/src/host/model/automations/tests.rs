use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Spec, Surface, Target},
    automations::{Schedule, SchedulePattern, SessionMode},
    model::ProjectKind,
    workspace_model::ModelEdit,
};

pub(super) fn test_identity() -> crate::automations::DirectoryIdentity {
    crate::automations::DirectoryIdentity {
        device: 1,
        inode: 1,
    }
}

pub(super) fn fixture() -> (Registry, tempfile::TempDir, Definition) {
    let parent = std::env::temp_dir().canonicalize().unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap();
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let repository = directory.path().to_owned();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Automation fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let definition = Definition {
        name: "Review daily".into(),
        prompt: "Review the fixture".into(),
        agent: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: repository,
                placement: None,
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        when: crate::automations::When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "America/Vancouver".into(),
        }),
        builtin: None,
        bot: Default::default(),
        visibility: Some(crate::automations::Visibility::Headfull),
        session_mode: SessionMode::Reuse,
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: None,
    };
    (registry, directory, definition)
}

#[test]
fn legacy_saved_automation_defaults_to_visible_without_rewriting_its_records() {
    use crate::automations::Visibility;

    let (mut registry, _directory, mut definition) = fixture();
    definition.visibility = None;
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    assert_eq!(automation.definition.visibility, Some(Visibility::Headfull));
    let id = automation.id.to_string();
    let mut record = serde_json::to_value(&automation).unwrap();
    let mut summary = serde_json::to_value(automation.summary(None)).unwrap();
    record["definition"]
        .as_object_mut()
        .unwrap()
        .remove("visibility");
    summary.as_object_mut().unwrap().remove("visibility");
    registry
        .db
        .execute(
            "UPDATE automations SET record=?2,summary=?3 WHERE id=?1",
            params![id, record.to_string(), summary.to_string()],
        )
        .unwrap();
    registry
        .db
        .execute(
            "UPDATE automation_revisions SET definition=?2 WHERE automation=?1",
            params![id, record["definition"].to_string()],
        )
        .unwrap();

    let saved = registry.automation(automation.id).unwrap();
    assert_eq!(saved.definition.visibility, Some(Visibility::Headfull));
    assert_eq!(saved.revision, automation.revision);
    assert_eq!(
        registry.automations(None, 10).unwrap()[0].visibility,
        Visibility::Headfull
    );
    assert_eq!(
        registry
            .project_automations(&saved.definition.agent.target.repository, None, 10)
            .unwrap()[0]
            .visibility,
        Visibility::Headfull,
    );
    assert_eq!(
        read_definition(&registry.db, automation.id, automation.execution_revision)
            .unwrap()
            .visibility,
        Some(Visibility::Headfull),
    );
    let raw: String = registry
        .db
        .query_row("SELECT record FROM automations WHERE id=?1", [id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(raw, record.to_string());
}

/// Whoever sent it may not have heard that it was made.
#[test]
fn an_automation_sent_again_under_its_id_is_the_one_already_made() {
    let (mut registry, _directory, definition) = fixture();
    let id = Uuid::new_v4();
    let made = registry
        .create_automation_as(id, definition.clone(), 100, test_identity())
        .unwrap();
    assert_eq!(made.id, id);
    let again = registry
        .create_automation_as(id, definition.clone(), 200, test_identity())
        .unwrap();
    assert_eq!(again, made);
    assert_eq!(registry.automations(None, 10).unwrap().len(), 1);

    // What was written since is neither dropped nor made into another.
    let mut other = definition.clone();
    other.prompt.push_str(" And say so.");
    let refusal = registry
        .create_automation_as(id, other, 200, test_identity())
        .unwrap_err();
    assert_eq!(refusal, crate::automations::SAVED_OTHERWISE);
    assert_eq!(registry.automation(id).unwrap(), made);

    registry.remove_automation(id, made.revision, 300).unwrap();
    let refusal = registry
        .create_automation_as(id, definition, 400, test_identity())
        .unwrap_err();
    assert_eq!(refusal, crate::automations::REMOVED_SINCE);
    assert_eq!(
        registry.automation(id).unwrap_err(),
        crate::automations::NOT_FOUND
    );
    assert!(registry.automations(None, 10).unwrap().is_empty());
}

/// It is sent with the words it was exported with, and saved with the
/// command's own for its folder.
#[test]
fn one_that_follows_a_command_is_known_when_it_is_sent_again() {
    let (mut registry, _directory, mut definition) = fixture();
    let command = registry
        .create_command(Uuid::new_v4(), saved_command("Look into {{project}}", None))
        .unwrap();
    definition.session_mode = SessionMode::Fresh;
    definition.prompt = "Look into \"project\": \".\"".into();
    definition.command = Some(CommandChoice {
        id: command.id,
        name: "Tidy up".into(),
        revision: Some(command.revision),
        input: None,
        question: None,
    });
    let id = Uuid::new_v4();
    let made = registry
        .create_automation_as(id, definition.clone(), 100, test_identity())
        .unwrap();
    assert_ne!(made.definition.prompt, definition.prompt);
    let again = registry
        .create_automation_as(id, definition.clone(), 200, test_identity())
        .unwrap();
    assert_eq!(again, made);
    assert_eq!(registry.automations(None, 10).unwrap().len(), 1);

    // One that runs something else is still another.
    definition.command = None;
    let refusal = registry
        .create_automation_as(id, definition, 300, test_identity())
        .unwrap_err();
    assert_eq!(refusal, crate::automations::SAVED_OTHERWISE);
}

#[test]
fn automation_name_must_survive_pane_title_normalization() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.name = " \u{200e} \u{2066} ".into();
    let error = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap_err();
    assert!(error.contains("automation name"), "{error}");

    definition.name = "\u{200e}Morning review\u{2066}".into();
    registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
}

#[test]
fn boot_evidence_survives_revision_changes_and_repeated_agent_pins() {
    let (mut registry, directory, definition) = fixture();
    let identity = |device: u64, boot: &str| -> TargetIdentity {
        decode(
            &serde_json::json!({
                "device": device, "inode": 256,
                "fingerprint": {
                    "boot": boot, "filesystem": [123, 456], "filesystem_type": 1,
                    "created": {"secs": 42, "nanos": 0}
                }
            })
            .to_string(),
        )
        .unwrap()
    };
    let initial = identity(11, "boot-a");
    let after_boot = identity(12, "boot-b");
    let another_boot = identity(13, "boot-c");
    let automation = registry
        .create_automation(definition.clone(), 100, initial.raw().clone())
        .unwrap();
    let accepted = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let agent = accepted.accepted.unwrap().agent.id;
    registry
        .pin_agent_directory(
            agent,
            crate::agent_execution::DirectoryIdentity {
                device: initial.raw().device,
                inode: initial.raw().inode,
            },
        )
        .unwrap();
    // An unchanged save can acquire evidence while the exact legacy
    // identity still matches, even if the associated firing is active.
    let saved = registry
        .edit_automation(
            automation.id,
            automation.revision,
            definition,
            300,
            initial.clone(),
        )
        .unwrap();
    assert_eq!(saved.execution_revision, automation.execution_revision);
    assert_eq!(saved.reuse_agent, Some(agent));
    let resumed = registry
        .set_automation_enabled(saved.id, saved.revision, None, true, 400)
        .unwrap();
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let (_, saved_target) = registry.automation_for_start(resumed.id).unwrap();
    assert_eq!(saved_target, initial);
    assert!(saved_target.matches(&after_boot));
    assert!(saved_target.matches(&another_boot));
    assert_eq!(
        registry.automation_agent_directory(agent).unwrap(),
        Some(initial)
    );

    registry
        .pin_automation_agent_directory(agent, &after_boot)
        .unwrap();
    assert!(
        registry
            .pin_automation_agent_directory(agent, &identity(13, "boot-b"))
            .is_err()
    );
    registry
        .pin_automation_agent_directory(agent, &another_boot)
        .unwrap();
    assert_eq!(
        registry.automation_agent_directory(agent).unwrap(),
        Some(another_boot)
    );
}

#[test]
fn legacy_automation_target_keeps_its_definition_after_reopen() {
    let (mut registry, directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let mut legacy = serde_json::to_value(&created).unwrap();
    let target = &mut legacy["definition"]["agent"]["target"];
    target.as_object_mut().unwrap().remove("placement");
    target["channel"] = serde_json::Value::Null;
    registry
        .db
        .execute(
            "UPDATE automations SET record=?2 WHERE id=?1",
            params![created.id.to_string(), legacy.to_string()],
        )
        .unwrap();
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let restored = registry.automation(created.id).unwrap();
    assert_eq!(restored.definition, definition);
    assert_eq!(restored.channel, created.channel);
    assert_eq!(registry.automations(None, 100).unwrap().len(), 1);
}

#[test]
fn definition_reopens_disabled_and_enable_requires_current_consent() {
    let (mut registry, directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    assert!(!created.enabled);
    assert!(created.next.is_none());
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry.automation(created.id).unwrap().definition,
        definition
    );
    let next = Some(Occurrence {
        due_ms: 1000,
        local: "2026-09-27T09:00".into(),
    });
    assert!(
        registry
            .set_automation_enabled(created.id, 1, next.clone(), false, 200)
            .is_err()
    );
    let enabled = registry
        .set_automation_enabled(created.id, 1, next, true, 200)
        .unwrap();
    assert!(enabled.enabled);
    assert_eq!(enabled.revision, 2);
    assert!(
        registry
            .set_automation_enabled(created.id, 1, None, false, 201)
            .is_err()
    );
}

#[test]
fn cancellation_racing_successful_precheck_receipt_never_accepts_a_provider_run() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 5,
    });
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    registry
        .cancel_unstarted_automation_firing(automation.id, claim.firing.id, 210)
        .unwrap();
    // The child already finished, but its receipt had not yet authorized
    // provider acceptance. Cancellation wins that transaction boundary.
    assert!(
        registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                220
            )
            .unwrap()
            .is_none()
    );
    let firing = registry.automation_firing(claim.firing.id).unwrap();
    assert_eq!(firing.state, FiringState::Cancelled);
    assert!(firing.run.is_none());
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM agent_runs", [], |row| row
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
}

#[test]
fn rename_preserves_schedule_but_material_edit_pauses_and_fences_old_requests() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let next = Some(Occurrence {
        due_ms: 1000,
        local: "2026-09-27T09:00".into(),
    });
    let enabled = registry
        .set_automation_enabled(created.id, 1, next.clone(), true, 200)
        .unwrap();
    let mut renamed = definition;
    renamed.name = "New name".into();
    let renamed = registry
        .edit_automation(
            created.id,
            enabled.revision,
            renamed,
            300,
            crate::automations::DirectoryIdentity {
                device: 9,
                inode: 9,
            },
        )
        .unwrap();
    assert!(renamed.enabled);
    assert_eq!(renamed.execution_revision, enabled.execution_revision);
    assert_eq!(renamed.next, next);
    assert_eq!(
        renamed.target_identity, created.target_identity,
        "a name-only edit cannot silently adopt a replaced directory"
    );
    let mut changed = renamed.definition.clone();
    changed.prompt = "Different authorized work".into();
    let changed = registry
        .edit_automation(created.id, renamed.revision, changed, 400, test_identity())
        .unwrap();
    assert!(!changed.enabled);
    assert!(changed.next.is_none());
    assert_ne!(changed.execution_revision, renamed.execution_revision);
    assert!(
        registry
            .set_automation_enabled(created.id, renamed.revision, next, true, 500)
            .is_err()
    );
}

#[test]
fn only_what_starts_a_bot_can_change_during_a_run_which_goes_on() {
    use crate::automations::When;
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let schedule = created.definition.when.schedule().unwrap();
    let schedule = Compiled::new(schedule).unwrap();
    let next = schedule.next_after(200).unwrap();
    let later = schedule.next_after(next.due_ms).unwrap();
    let due = next.due_ms;
    let on = registry
        .set_automation_enabled(created.id, 1, Some(next.clone()), true, 200)
        .unwrap();
    let run = registry
        .claim_automation(
            on.id,
            on.execution_revision,
            Some(&next),
            Trigger::Scheduled {
                occurrence: next.clone(),
            },
            Some(later),
            false,
            None,
            due,
        )
        .unwrap();
    assert_eq!(run.firing.trigger_id, Some(1));
    let accepted = run.accepted.expect("it starts");
    bind_fixture_agent(&mut registry, &accepted.agent);
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            crate::agent_execution::Update::Started {
                provider_key: "turn".into(),
            },
            due + 10,
        )
        .unwrap();
    let saved = registry.automation(on.id).unwrap();
    let mut other = saved.definition.clone();
    other.prompt = "Something else".into();
    assert!(
        registry
            .edit_automation(on.id, saved.revision, other, due + 20, test_identity())
            .is_err()
    );
    let mut more = saved.definition;
    let added = more.add_trigger(When::External { label: None }).unwrap();
    more.remove_trigger(1).unwrap();
    let edited = registry
        .edit_automation(on.id, saved.revision, more, due + 30, test_identity())
        .unwrap();
    assert!(!edited.enabled);
    assert_eq!(edited.active_firing, Some(run.firing.id));
    let ids: Vec<_> = edited.definition.triggers().map(|(id, _)| id).collect();
    assert_eq!(ids, [added]);
    let going = registry.automation_run_detail(run.firing.id).unwrap();
    assert!(going.firing.state.is_active());
    assert_eq!(going.firing.trigger_id, Some(1));
    assert!(
        going.definition.trigger(1).is_some(),
        "as it was when it started"
    );
}

#[test]
fn removal_tombstones_identity_without_reopening_stale_enable() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    registry
        .remove_automation(created.id, created.revision, 200)
        .unwrap();
    assert!(registry.automation(created.id).is_err());
    assert!(registry.automations(None, 100).unwrap().is_empty());
    assert!(
        registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(Occurrence {
                    due_ms: 1000,
                    local: "2026-09-27T09:00".into()
                }),
                true,
                300
            )
            .is_err()
    );
    let retained: usize = registry
        .db
        .query_row(
            "SELECT count(*) FROM automations WHERE id=?1 AND deleted_ms IS NOT NULL",
            [created.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 1);
}

#[test]
fn manual_claim_and_acceptance_survive_reopen_without_a_second_run() {
    let (mut registry, directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let trigger = crate::automations::Trigger::Manual {
        request: Uuid::new_v4(),
    };
    let claimed = registry
        .claim_automation(
            automation.id,
            1,
            None,
            trigger.clone(),
            None,
            true,
            None,
            200,
        )
        .unwrap();
    assert!(claimed.created);
    let accepted = claimed.accepted.unwrap();
    assert_eq!(claimed.firing.run, Some(accepted.run.id));
    assert_eq!(
        registry.automation(automation.id).unwrap().channel,
        Some(accepted.agent.channel().unwrap())
    );
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let repeated = registry
        .claim_automation(automation.id, 1, None, trigger, None, true, None, 300)
        .unwrap();
    assert!(!repeated.created);
    assert!(
        repeated.accepted.is_none(),
        "a retried claim cannot dispatch again"
    );
    assert_eq!(repeated.firing.id, claimed.firing.id);
    let count: usize = registry
        .db
        .query_row("SELECT count(*) FROM agent_runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        registry
            .automation_history(Some(automation.id), None, 100)
            .unwrap()
            .firings
            .len(),
        1
    );
}

#[test]
fn automation_global_history_pages_removed_definitions_with_immutable_names() {
    use crate::{
        automations::{Precheck, SkipReason, Trigger},
        host::automations::precheck::Outcome,
    };
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(Precheck {
        command: "exit 1".into(),
        timeout_seconds: 1,
    });
    let mut expected = std::collections::BTreeMap::new();
    for index in 0..3 {
        definition.name = format!("Retained {index}");
        let automation = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        definition.name.push_str(" renamed");
        let automation = registry
            .edit_automation(
                automation.id,
                automation.revision,
                definition.clone(),
                150,
                test_identity(),
            )
            .unwrap();
        assert_eq!(
            automation.execution_revision, 1,
            "renaming preserves execution consent"
        );
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        registry
            .finish_automation_precheck(
                claim.firing.id,
                Outcome::Stopped {
                    state: FiringState::Skipped,
                    skip: Some(SkipReason::PrecheckExit),
                    diagnostic: "not ready".into(),
                },
                300,
            )
            .unwrap();
        let accepted_name = definition.name.clone();
        definition.name.push_str(" after run");
        let automation = registry
            .edit_automation(
                automation.id,
                automation.revision,
                definition.clone(),
                350,
                test_identity(),
            )
            .unwrap();
        assert_eq!(
            registry
                .automation_run_detail(claim.firing.id)
                .unwrap()
                .definition
                .name,
            accepted_name
        );
        registry
            .remove_automation(automation.id, automation.revision, 400)
            .unwrap();
        expected.insert(claim.firing.id, accepted_name);
    }
    assert!(registry.automations(None, 100).unwrap().is_empty());
    let mut cursor = None;
    let mut observed = std::collections::BTreeMap::new();
    loop {
        let page = registry.automation_history(None, cursor, 1).unwrap();
        assert_eq!(page.firings.len(), 1);
        let firing = &page.firings[0];
        assert!(observed.insert(firing.id, firing.name.clone()).is_none());
        let Some(next) = page.next else { break };
        cursor = Some(next);
    }
    assert_eq!(observed, expected);
}

#[test]
fn disabled_precheck_cannot_accept_even_after_reenable() {
    use crate::automations::{Precheck, SkipReason, Trigger};
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(Precheck {
        command: "exit 0".into(),
        timeout_seconds: 5,
    });
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let due = Occurrence {
        due_ms: 200,
        local: "2026-09-27T09:00".into(),
    };
    let next = Occurrence {
        due_ms: 400,
        local: "2026-09-28T09:00".into(),
    };
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(due.clone()), true, 150)
        .unwrap();
    let claimed = registry
        .claim_automation(
            automation.id,
            enabled.execution_revision,
            Some(&due),
            Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(next.clone()),
            false,
            None,
            200,
        )
        .unwrap();
    assert_eq!(claimed.firing.state, FiringState::Prechecking);
    let disabled = registry
        .set_automation_enabled(automation.id, enabled.revision, None, false, 210)
        .unwrap();
    registry
        .set_automation_enabled(automation.id, disabled.revision, Some(next), true, 220)
        .unwrap();
    assert!(
        registry
            .finish_automation_precheck(
                claimed.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                230
            )
            .unwrap()
            .is_none()
    );
    let firing = read_firing(&registry.db, claimed.firing.id).unwrap();
    assert_eq!(firing.state, FiringState::Skipped);
    assert_eq!(firing.skip, Some(SkipReason::DefinitionChanged));
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    let count: usize = registry
        .db
        .query_row("SELECT count(*) FROM agent_runs", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn failed_acceptance_retains_history_without_partial_agent_or_channel() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    // The target may disappear after the definition was saved. Acceptance
    // must fail within the same transaction that records the firing.
    registry.db.execute("DELETE FROM projects", []).unwrap();
    let claimed = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    assert_eq!(claimed.firing.state, FiringState::Failed);
    assert!(claimed.accepted.is_none());
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    for table in ["agents", "agent_runs", "channels"] {
        let count: usize = registry
            .db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table} must roll back");
    }
}

#[test]
fn overlap_records_a_skip_without_taking_the_active_slot() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let first = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let second = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            201,
        )
        .unwrap();
    assert_eq!(second.firing.state, FiringState::Skipped);
    assert_eq!(
        second.firing.skip,
        Some(crate::automations::SkipReason::Overlap)
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(first.firing.id)
    );
    assert!(second.accepted.is_none());
}

#[test]
fn precheck_capacity_includes_interrupted_owners_until_cleanup_is_proved() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "exit 0".into(),
        timeout_seconds: 1,
    });
    let mut firings = Vec::new();
    for _ in 0..crate::automations::MAX_CONCURRENT_PRECHECKS {
        let automation = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        firings.push(claim.firing.id);
    }
    assert_eq!(registry.active_automation_firings().unwrap().len(), 4);
    assert_eq!(registry.automation_update_blockers().unwrap().len(), 4);
    let extra = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let trigger = crate::automations::Trigger::Manual {
        request: Uuid::new_v4(),
    };
    assert!(
        registry
            .claim_automation(extra.id, 1, None, trigger.clone(), None, true, None, 201)
            .is_err()
    );
    registry
        .interrupt_automation_precheck(
            firings[0],
            "Owner disappeared without a cleanup receipt".into(),
            202,
        )
        .unwrap();
    assert_eq!(
        registry.automation_update_blockers().unwrap().len(),
        4,
        "uncertain cleanup remains visible in planned update impact"
    );
    assert_eq!(
        registry.retired_automation_precheck(firings[0]).unwrap(),
        None,
        "uncertain cleanup keeps every precheck proof even with a terminal history state"
    );
    assert!(
        registry
            .claim_automation(extra.id, 1, None, trigger.clone(), None, true, None, 203)
            .is_err()
    );
    registry
        .finish_automation_precheck(
            firings[1],
            crate::host::automations::precheck::Outcome::Stopped {
                state: FiringState::Skipped,
                skip: Some(crate::automations::SkipReason::PrecheckExit),
                diagnostic: "not ready".into(),
            },
            204,
        )
        .unwrap();
    assert_eq!(
        registry.retired_automation_precheck(firings[1]).unwrap(),
        Some(1)
    );
    assert!(
        registry
            .claim_automation(extra.id, 1, None, trigger, None, true, None, 205)
            .is_ok()
    );
    assert_eq!(registry.active_automation_firings().unwrap().len(), 4);
    // A delayed receipt can prove cleanup after an earlier uncertain
    // observation. It must release the claim without resending work.
    assert!(
        registry
            .finish_automation_precheck(
                firings[0],
                crate::host::automations::precheck::Outcome::Passed,
                206,
            )
            .unwrap()
            .is_none()
    );
    let interrupted = read_firing(&registry.db, firings[0]).unwrap();
    assert_eq!(interrupted.state, FiringState::Interrupted);
    assert!(interrupted.run.is_none());
    let owner = registry.automation(interrupted.automation).unwrap();
    assert!(owner.active_firing.is_none());
    assert!(owner.blocked.is_none());
    assert!(!owner.enabled);
    assert_eq!(registry.active_automation_firings().unwrap().len(), 3);
    assert_eq!(registry.automation_update_blockers().unwrap().len(), 3);
}

#[test]
fn disabling_before_dispatch_atomically_cancels_and_releases_unused_agent() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    // Placement may advance after acceptance; cancellation must preserve
    // the current record rather than copying the acceptance snapshot back.
    let destination = crate::model::ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: destination,
            repository: accepted.agent.spec.target.repository.clone(),
            title: "moved".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let mut current = registry.agent(accepted.agent.id).unwrap();
    current.placement = crate::agent_execution::Placement::Channel(destination);
    registry
        .db
        .execute(
            "UPDATE agents SET record=?2 WHERE id=?1",
            params![current.id.to_string(), encode(&current).unwrap()],
        )
        .unwrap();
    let enabled = enable_fixture(&mut registry, &automation);
    registry
        .set_automation_enabled(automation.id, enabled.revision, None, false, 201)
        .unwrap();
    assert!(!registry.claim_agent_dispatch(&accepted, 202).unwrap());
    let pending = registry.pending_automation_attention(100).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].receipt.run, accepted.run.id);
    assert_eq!(
        pending[0].event.evidence.kind,
        crate::notifications::Kind::Cancelled
    );
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        crate::agent_execution::State::Cancelled
    );
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().placement,
        current.placement
    );
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    assert_eq!(
        read_firing(&registry.db, claim.firing.id).unwrap().state,
        FiringState::Cancelled
    );
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM agent_dispatches", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn replaced_target_requires_new_consent_even_when_its_path_is_unchanged() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            created.id,
            1,
            Some(Occurrence {
                due_ms: 1000,
                local: "2026-09-27T09:00".into(),
            }),
            true,
            200,
        )
        .unwrap();
    let replacement = crate::automations::DirectoryIdentity {
        device: 1,
        inode: 99,
    };
    let edited = registry
        .edit_automation(
            created.id,
            enabled.revision,
            definition,
            300,
            replacement.clone(),
        )
        .unwrap();
    assert!(!edited.enabled);
    assert!(edited.next.is_none());
    assert_eq!(edited.target_identity, replacement);
    assert!(edited.execution_revision > enabled.execution_revision);
}

#[test]
fn project_close_and_reopen_does_not_revive_a_queued_precheck() {
    let (mut registry, _directory, mut definition) = fixture();
    let repository = definition.agent.target.repository.clone();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 1,
    });
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: repository.clone(),
        })
        .unwrap();
    let paused = registry.automation(automation.id).unwrap();
    assert!(!paused.enabled);
    assert!(paused.execution_revision > claim.firing.revision);
    assert_eq!(paused.active_firing, Some(claim.firing.id));
    registry
        .apply(&ModelEdit::ReopenProject {
            repository,
            name: "Reopened".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    assert!(
        registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                300
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(
        registry.automation_firing(claim.firing.id).unwrap().skip,
        Some(crate::automations::SkipReason::DefinitionChanged)
    );
    assert!(!registry.automation(automation.id).unwrap().enabled);
}

#[test]
fn authority_failure_closes_only_an_unclaimed_launch_and_pauses_its_schedule() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    registry
        .fail_automation_start(
            claim.firing.id,
            "Target was replaced".into(),
            201,
            Some(StartProblem::Folder),
        )
        .unwrap();
    let pending = registry.pending_automation_attention(100).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].receipt.run, accepted.run.id);
    assert_eq!(
        pending[0].event.evidence.kind,
        crate::notifications::Kind::Failed
    );
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        crate::agent_execution::State::Failed
    );
    assert!(registry.agent(accepted.agent.id).unwrap().closed);
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    assert!(!registry.automation(automation.id).unwrap().enabled);

    let second = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            202,
        )
        .unwrap();
    let accepted = second.accepted.unwrap();
    assert!(registry.claim_agent_dispatch(&accepted, 203).unwrap());
    assert!(
        registry
            .fail_automation_start(
                second.firing.id,
                "Late error".into(),
                204,
                Some(StartProblem::Folder)
            )
            .is_err()
    );
    assert_eq!(
        registry.pending_automation_attention(100).unwrap()[0].receipt,
        pending[0].receipt
    );
    assert_eq!(registry.pending_automation_attention(100).unwrap().len(), 1);
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        crate::agent_execution::State::Accepted
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(second.firing.id)
    );
}

#[test]
fn attention_staging_failure_rolls_back_direct_start_failure_and_dispatch_cancellation() {
    for dispatch_cancellation in [false, true] {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        let accepted = claim.accepted.unwrap();
        if dispatch_cancellation {
            let enabled = enable_fixture(&mut registry, &automation);
            registry
                .set_automation_enabled(automation.id, enabled.revision, None, false, 201)
                .unwrap();
        }
        let before_model = registry.model().unwrap();
        let before_definition = registry.automation(automation.id).unwrap();
        let before_firing = registry.automation_firing(claim.firing.id).unwrap();
        registry
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER fail_attention BEFORE INSERT ON automation_run_attention
                BEGIN SELECT RAISE(ABORT, 'fixture attention staging failure'); END;",
            )
            .unwrap();
        if dispatch_cancellation {
            assert!(registry.claim_agent_dispatch(&accepted, 202).is_err());
        } else {
            assert!(
                registry
                    .fail_automation_start(
                        claim.firing.id,
                        "Rejected".into(),
                        202,
                        Some(StartProblem::Folder)
                    )
                    .is_err()
            );
        }
        assert_eq!(registry.agent_run(accepted.run.id).unwrap(), accepted.run);
        assert_eq!(registry.agent(accepted.agent.id).unwrap(), accepted.agent);
        assert_eq!(
            registry.automation(automation.id).unwrap(),
            before_definition
        );
        assert_eq!(
            registry.automation_firing(claim.firing.id).unwrap(),
            before_firing
        );
        assert_eq!(registry.model().unwrap(), before_model);
        assert!(
            registry
                .pending_automation_attention(100)
                .unwrap()
                .is_empty()
        );
        registry
            .db
            .execute_batch("DROP TRIGGER fail_attention")
            .unwrap();
        let expected = if dispatch_cancellation {
            assert!(!registry.claim_agent_dispatch(&accepted, 202).unwrap());
            crate::notifications::Kind::Cancelled
        } else {
            registry
                .fail_automation_start(
                    claim.firing.id,
                    "Rejected".into(),
                    202,
                    Some(StartProblem::Folder),
                )
                .unwrap();
            crate::notifications::Kind::Failed
        };
        assert_eq!(
            registry.pending_automation_attention(100).unwrap()[0]
                .event
                .evidence
                .kind,
            expected
        );
    }
}

/// Nothing else tells of a precheck that never answered: there is no agent
/// whose run failed, and the automation stays on to fail so again.
#[test]
fn a_scheduled_precheck_that_fails_makes_one_notice_a_day() {
    use crate::host::{automations::precheck::Outcome, model::automation_sign_ins::Missed};
    const HOUR: u64 = 60 * 60 * 1_000;
    let at = |hour: u64| Occurrence {
        due_ms: hour * HOUR,
        local: format!("hour {hour}"),
    };
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "git fetch".into(),
        timeout_seconds: 30,
    });
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let id = automation.id;
    let enabled = registry
        .set_automation_enabled(id, 1, Some(at(1)), true, 200)
        .unwrap();
    let run = |registry: &mut Registry, hour: u64, state, skip| {
        let claim = registry
            .claim_automation(
                id,
                enabled.execution_revision,
                registry.automation(id).unwrap().next.as_ref(),
                crate::automations::Trigger::Scheduled {
                    occurrence: at(hour),
                },
                Some(at(hour + 1)),
                false,
                None,
                hour * HOUR,
            )
            .unwrap();
        registry
            .finish_automation_precheck(
                claim.firing.id,
                Outcome::Stopped {
                    state,
                    skip,
                    diagnostic: "The command timed out".into(),
                },
                hour * HOUR + 1,
            )
            .unwrap();
        let told = registry.untold_wait(hour * HOUR + 1).unwrap();
        if let Some(told) = &told {
            registry.told_of_wait(told).unwrap();
        }
        told.map(|told| told.missed)
    };
    // One that says no was asked, and answered.
    let no = Some(crate::automations::SkipReason::PrecheckExit);
    assert_eq!(run(&mut registry, 1, FiringState::Skipped, no), None);
    assert_eq!(
        run(&mut registry, 2, FiringState::Failed, None),
        Some(Some(Missed::Failed))
    );
    assert_eq!(run(&mut registry, 3, FiringState::Failed, None), None);
    // Nor do the many of a short interval push out that the reader was told.
    let tx = registry.db.transaction().unwrap();
    tx.execute(
        "INSERT OR IGNORE INTO automation_precheck_history_cleanup(firing, revision, evidence)
         SELECT id, revision, 'retired' FROM automation_firings",
        [],
    )
    .unwrap();
    history::prune(&tx, Some(id), 4 * HOUR, 1).unwrap();
    let left: usize = tx
        .query_row("SELECT count(*) FROM automation_firings", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(left, 2, "the one told of, and the newest");
    tx.commit().unwrap();
    assert_eq!(run(&mut registry, 4, FiringState::Failed, None), None);
    // The next night's fails a little sooner than that of the night before.
    assert_eq!(
        run(&mut registry, 25, FiringState::Failed, None),
        Some(Some(Missed::Failed))
    );
}

/// The reader hears of an automation's missed runs once a day, unless the
/// latest of them still runs, or its automation is gone.
#[test]
fn a_missed_run_makes_one_notice_a_day() {
    use crate::automations::SkipReason;
    const HOUR: u64 = 60 * 60 * 1_000;
    let at = |hour: u64| Occurrence {
        due_ms: hour * HOUR,
        local: format!("hour {hour}"),
    };
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let id = automation.id;
    let enabled = registry
        .set_automation_enabled(id, 1, Some(at(1)), true, 200)
        .unwrap();
    let miss = |registry: &mut Registry, due, next, now| {
        registry
            .skip_automation_deadlines(id, enabled.execution_revision, &at(due), at(next), now)
            .unwrap()
    };
    miss(&mut registry, 1, 3, 3 * HOUR + 1);
    assert_eq!(registry.untold_wait(3 * HOUR + 1).unwrap(), None);

    let missed = miss(&mut registry, 3, 5, 4 * HOUR);
    let told = registry.untold_wait(4 * HOUR).unwrap().expect("a notice");
    assert_eq!(told.automation, id);
    assert_eq!(
        told.missed,
        Some(crate::host::model::automation_sign_ins::Missed::Skipped(
            SkipReason::MissedDeadline
        ))
    );
    assert_eq!(
        told.evidence_key(),
        format!("automation:{id}:skipped:{}:{}", missed.id, 4 * HOUR)
    );
    registry.told_of_wait(&told).unwrap();
    miss(&mut registry, 5, 7, 6 * HOUR);
    assert_eq!(registry.untold_wait(6 * HOUR).unwrap(), None);
    // Nothing but the reader ends it.
    assert!(registry.wait_notices_over().unwrap().is_empty());
    assert!(
        !registry
            .automation_attention_resolved(id, told.sequence)
            .unwrap()
    );

    miss(&mut registry, 7, 40, 28 * HOUR);
    let again = registry.untold_wait(28 * HOUR).unwrap().expect("a notice");
    assert_ne!(again.evidence_key(), told.evidence_key());
    let revision = registry.automation(id).unwrap().revision;
    registry.remove_automation(id, revision, 29 * HOUR).unwrap();
    assert_eq!(registry.untold_wait(29 * HOUR).unwrap(), None);
}

/// A daemon from before a run could wait unsent would take it for one whose
/// outcome was lost, and stop its automation.
#[test]
fn going_back_a_release_settles_a_run_that_was_never_sent() {
    let run = went_back(|_, _| {});
    assert_eq!(run.result.text, "");
}

/// So would it one its account stopped, which had started. What that run said
/// is kept.
#[test]
fn going_back_a_release_settles_a_run_that_waits_for_its_account() {
    let run = went_back(|registry, claimed| {
        let mut firing = claimed.firing.clone();
        firing.state = FiringState::Running;
        let result = crate::agent_execution::ResultSummary {
            text: "Half of the notes.".into(),
            ..Default::default()
        };
        let db = &registry.db;
        db.execute(
            "UPDATE automation_firings SET state = ?2, record = ?3 WHERE id = ?1",
            params![
                firing.id.to_string(),
                encode(&firing.state).unwrap(),
                encode(&firing).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agent_run_limits(run, session, stopped_ms, stops, result, prompt)
             VALUES (?1, ?2, 300, 1, ?3, NULL)",
            params![
                firing.run.unwrap().to_string(),
                Uuid::new_v4().to_string(),
                encode(&result).unwrap()
            ],
        )
        .unwrap();
    });
    assert_eq!(run.result.text, "Half of the notes.");
}

/// The run an automation accepted, as `arrange` left it, once the registry
/// went back a release: it failed, and the automation is free to go on.
fn went_back(arrange: impl FnOnce(&Registry, &super::Claimed)) -> crate::agent_execution::Run {
    let (mut registry, directory, definition) = fixture();
    let id = registry
        .create_automation(definition, 100, test_identity())
        .unwrap()
        .id;
    let claimed = registry
        .claim_automation(
            id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let run = claimed.accepted.as_ref().expect("a run").run.id;
    arrange(&registry, &claimed);
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    super::super::schema::downgrade(&path, 65).unwrap();
    let registry = Registry::at(&path).unwrap();
    let firing = registry
        .automation_run_detail(claimed.firing.id)
        .unwrap()
        .firing;
    assert_eq!(firing.state, FiringState::Failed);
    assert!(firing.finished_ms.is_some());
    let run = registry.agent_run(run).unwrap();
    assert_eq!(run.state, crate::agent_execution::State::Failed);
    let automation = registry.automation(id).unwrap();
    assert_eq!(automation.active_firing, None);
    assert_eq!(automation.blocked, None);
    run
}

#[test]
fn missed_interval_is_one_durable_record_before_the_latest_claim() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let old = Occurrence {
        due_ms: 1000,
        local: "2020-01-01T00:00".into(),
    };
    let latest = Occurrence {
        due_ms: 9000,
        local: "2026-09-27T09:00".into(),
    };
    let enabled = registry
        .set_automation_enabled(automation.id, 1, Some(old.clone()), true, 200)
        .unwrap();
    registry
        .skip_automation_deadlines(
            automation.id,
            enabled.execution_revision,
            &old,
            latest.clone(),
            9999,
        )
        .unwrap();
    assert!(
        registry
            .skip_automation_deadlines(
                automation.id,
                enabled.execution_revision,
                &old,
                latest.clone(),
                9999
            )
            .is_err()
    );
    let claim = registry
        .claim_automation(
            automation.id,
            enabled.execution_revision,
            Some(&latest),
            crate::automations::Trigger::Scheduled {
                occurrence: latest.clone(),
            },
            Some(Occurrence {
                due_ms: 10_000,
                local: "2026-09-27T09:01".into(),
            }),
            false,
            None,
            9999,
        )
        .unwrap();
    assert!(claim.accepted.is_some());
    let history = registry
        .automation_history(Some(automation.id), None, 10)
        .unwrap();
    assert_eq!(history.firings.len(), 2);
    assert_eq!(
        history
            .firings
            .iter()
            .filter(|firing| firing.skip == Some(crate::automations::SkipReason::MissedDeadline))
            .count(),
        1
    );
}

#[test]
fn disabling_after_dispatch_claim_cannot_cancel_committed_work() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    // Manual confirmation authorizes this single run while disabled.
    assert!(registry.claim_agent_dispatch(&accepted, 201).unwrap());
    let enabled = enable_fixture(&mut registry, &automation);
    registry
        .set_automation_enabled(automation.id, enabled.revision, None, false, 202)
        .unwrap();
    assert!(!registry.claim_agent_dispatch(&accepted, 203).unwrap());
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        crate::agent_execution::State::Accepted
    );
    assert!(!registry.agent(accepted.agent.id).unwrap().closed);
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(claim.firing.id)
    );
}

#[test]
fn dispatch_storage_error_is_not_misreported_as_policy_cancellation() {
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    registry
        .db
        .execute_batch("ALTER TABLE automation_firings RENAME TO unavailable_firings")
        .unwrap();
    assert!(registry.claim_agent_dispatch(&accepted, 201).is_err());
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        crate::agent_execution::State::Accepted
    );
    assert!(!registry.agent(accepted.agent.id).unwrap().closed);
}

#[test]
fn execution_reconciliation_keeps_waiting_active_and_uses_exact_durable_outcome() {
    use crate::agent_execution::{State, Update};
    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let automation = enable_fixture(&mut registry, &automation);
    let claimed = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let run = claimed.accepted.unwrap().run;
    let started = registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Started {
                provider_key: "exact-turn".into(),
            },
            210,
        )
        .unwrap();
    registry
        .update_agent_run(run.id, started.revision, Update::Waiting, 220)
        .unwrap();
    let waiting = registry
        .reconcile_automation_run(run.id, 230)
        .unwrap()
        .unwrap();
    assert_eq!(waiting.state, FiringState::Waiting);
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(claimed.firing.id)
    );

    let current = registry.agent_run(run.id).unwrap();
    registry
        .update_agent_run(
            run.id,
            current.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            250,
        )
        .unwrap();
    let done = registry
        .reconcile_automation_run(run.id, 260)
        .unwrap()
        .unwrap();
    assert_eq!(done.state, FiringState::Succeeded);
    assert_eq!(done.started_ms, Some(210));
    assert_eq!(done.finished_ms, Some(250));
    assert!(done.release_pending);
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(done.id)
    );
    let agent = registry.agent(run.agent).unwrap();
    assert!(
        registry
            .finish_automation_release(done.id, &agent, 265)
            .is_err(),
        "fresh run must be closed before another occurrence owns the slot"
    );
    assert_eq!(
        registry.reconcile_automation_run(run.id, 270).unwrap(),
        Some(done.clone())
    );
    registry
        .block_automation_release(done.id, "Provider cleanup is still pending".into(), 275)
        .unwrap();
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .blocked
            .is_some()
    );
    let blocked_audit = registry.automation_audit(automation.id, None, 100).unwrap();
    let blocked_receipt = &blocked_audit.events[0];
    // The reader hears of it once, however the reason is worded later.
    let notices = registry.pending_automation_notifications(100).unwrap();
    let [notice] = notices.as_slice() else {
        panic!("one notice: {notices:?}");
    };
    assert_eq!(notice.event(), blocked_receipt);
    assert!(
        registry
            .acknowledge_automation_notification(notice)
            .unwrap()
    );
    assert_eq!(blocked_receipt.cause, LifecycleCause::ReleaseBlocked);
    assert_eq!(
        blocked_receipt.actor,
        crate::automations::LifecycleActor::System
    );
    assert_eq!(blocked_receipt.firing, Some(done.id));
    assert_eq!(
        blocked_receipt.revision,
        registry.automation(automation.id).unwrap().revision
    );
    assert!(blocked_receipt.blocked && !blocked_receipt.enabled);
    assert!(
        !serde_json::to_string(&blocked_audit)
            .unwrap()
            .contains("Provider cleanup")
    );
    registry
        .block_automation_release(done.id, "Provider cleanup is still pending".into(), 277)
        .unwrap();
    assert_eq!(
        registry.automation_audit(automation.id, None, 100).unwrap(),
        blocked_audit
    );
    registry
        .block_automation_release(done.id, "Provider cleanup failed again".into(), 278)
        .unwrap();
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
    registry
        .finish_automation_release(done.id, &closed, 280)
        .unwrap();
    let recovered_audit = registry.automation_audit(automation.id, None, 100).unwrap();
    assert_eq!(
        recovered_audit.events[0].cause,
        LifecycleCause::ReleaseRecovered
    );
    assert_eq!(recovered_audit.events[0].firing, Some(done.id));
    assert!(!recovered_audit.events[0].blocked);
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .blocked
            .is_none()
    );
}

fn completed_run(
    registry: &mut Registry,
    definition: Definition,
) -> (Automation, Firing, crate::agent_execution::Agent) {
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    let agent = bind_fixture_agent(registry, &accepted.agent);
    let firing = finish_run(registry, &accepted.run, 205);
    (automation, firing, agent)
}

fn bind_fixture_agent(
    registry: &mut Registry,
    agent: &crate::agent_execution::Agent,
) -> crate::agent_execution::Agent {
    use crate::agent_execution::HostedSession;
    let mut session = crate::chat::fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        agent.spec.target.directory.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    // A completed hosted run has an authenticated live descriptor, unlike
    // the pre-host recipe returned by fresh_session.
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("automation-fixture"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("host"),
    });
    session.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor {
        protocol: crate::chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
    };
    registry
        .bind_agent(agent.id, None, HostedSession::Chat(session))
        .unwrap()
}

fn finish_run(registry: &mut Registry, run: &crate::agent_execution::Run, now: u64) -> Firing {
    use crate::agent_execution::{State, Update};
    let started = registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Started {
                provider_key: "fixture-turn".into(),
            },
            now,
        )
        .unwrap();
    registry
        .update_agent_run(
            run.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            now + 5,
        )
        .unwrap();
    registry
        .reconcile_automation_run(run.id, now + 15)
        .unwrap()
        .unwrap()
}

#[test]
fn a_visible_fresh_run_keeps_its_exact_pane_after_reopening_the_store() {
    use crate::model::{CardId, CardKind};
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = None;
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let run = firing.run.unwrap();
    let card = CardId::from_uuid(agent.id.as_uuid());

    assert!(
        registry
            .publish_automation_dispatch(agent.id, run)
            .unwrap()
            .is_some()
    );
    assert!(
        registry
            .publish_automation_dispatch(agent.id, run)
            .unwrap()
            .is_none()
    );
    assert!(registry.keeps_automation_pane(&agent).unwrap());
    assert!(
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .is_err()
    );
    registry
        .stop_agent_process(agent.session.as_ref().unwrap(), 231)
        .unwrap();
    let finished = registry.latest_agent_run(agent.id).unwrap();
    assert!(
        registry
            .settle_historical_automation(&agent, &finished, 232, true)
            .unwrap()
    );
    registry
        .finish_automation_release(firing.id, &agent, 233)
        .unwrap();

    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let view = registry.pane_view(card).unwrap().unwrap();
    assert_eq!(view.scope, agent.placement);
    let Some(crate::agent_execution::HostedSession::Chat(source)) = &agent.session else {
        panic!("expected the hosted chat");
    };
    assert_eq!(view.panes.len(), 1);
    assert_eq!(view.panes[0].id, card);
    assert_eq!(&view.panes[0].kind, &CardKind::Chat(source.clone()));
    assert_eq!(registry.agent(agent.id).unwrap(), agent);

    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap()
        .accepted
        .unwrap();
    assert_ne!(next.agent.id, agent.id);
    assert!(
        registry
            .publish_automation_dispatch(next.agent.id, next.run.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_fresh_run_keeps_its_explicitly_opened_pane() {
    let (mut registry, _, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let source = agent.session.as_ref().unwrap();
    let pane = registry.open_automation_pane(agent.id, source).unwrap();

    assert!(registry.keeps_automation_pane(&agent).unwrap());
    registry.stop_agent_process(source, 231).unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 232)
        .unwrap();
    assert_eq!(registry.pane_view(pane.id).unwrap().unwrap().panes, [pane]);
}

/// One an earlier version kept out of the window.
#[test]
fn a_hidden_run_stays_archived_through_downgrade_and_reupgrade() {
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headless);
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let source = agent.session.as_ref().unwrap();
    registry.stop_agent_process(source, 225).unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let history = registry.automation_run_detail(firing.id).unwrap();
    assert_eq!(history.agent.as_ref(), Some(&agent));
    assert!(registry.agents(None).unwrap().is_empty());

    drop(registry);
    let path = directory.path().join("model.sqlite3");
    let older_version = super::super::AUTOMATION_PANES_SCHEMA - 1;
    assert_eq!(
        Registry::downgrade_at(&path, older_version).unwrap(),
        Some(super::super::SCHEMA_VERSION)
    );
    let older = super::super::schema::open_readonly(&path).unwrap();
    let record: String = older
        .query_row(
            "SELECT record FROM agents WHERE id=?1 AND closed=1",
            [agent.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let closed: crate::agent_execution::Agent = decode(&record).unwrap();
    assert_eq!(
        closed,
        crate::agent_execution::Agent {
            closed: true,
            ..agent.clone()
        }
    );
    drop(older);

    let mut registry = Registry::at(&path).unwrap();
    assert!(registry.agents(None).unwrap().is_empty());
    assert!(registry.archived_automation_session(source.id()).unwrap());
    assert!(registry.agent_process_ended(agent.id).unwrap());
    assert_eq!(registry.automation_run_detail(firing.id).unwrap(), history);
    let pane = registry.open_automation_pane(agent.id, source).unwrap();
    assert!(registry.pane_view(pane.id).unwrap().is_some());
}

#[test]
fn a_saved_workspace_transcript_survives_firing_release() {
    use crate::agent_execution::HostedSession;

    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let run = firing.run.unwrap();
    let HostedSession::Chat(source) = agent.session.clone().unwrap() else {
        panic!("expected a hosted chat");
    };
    let transcript = crate::upgrade::floor::StoppedSnapshot {
        source: source.clone(),
        snapshot: crate::chat::Snapshot {
            title: Some("First automation run".into()),
            exited: true,
            ..Default::default()
        },
        limitation: None,
    };
    registry
        .save_automation_transcript(run, agent.id, &transcript)
        .unwrap();
    registry
        .publish_automation_dispatch(agent.id, run)
        .unwrap()
        .unwrap();
    registry
        .stop_agent_process(agent.session.as_ref().unwrap(), 240)
        .unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 241)
        .unwrap();
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry.automation_transcript(&source).unwrap(),
        Some(transcript)
    );
}

#[test]
fn save_latest_automation_transcript_updates_latest_firing_and_handles_pruned_or_failed_writes() {
    use crate::agent_execution::HostedSession;

    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Reuse;
    definition.visibility = Some(Visibility::Headless);
    let (automation, first_firing, agent) = completed_run(&mut registry, definition);
    let first_run = first_firing.run.unwrap();
    let HostedSession::Chat(source) = agent.session.clone().unwrap() else {
        panic!("expected a hosted chat");
    };
    registry
        .finish_automation_release(first_firing.id, &agent, 210)
        .unwrap();

    // Start and complete a second firing reusing the same agent.
    let second_claim = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            220,
        )
        .unwrap()
        .accepted
        .unwrap();
    assert_eq!(second_claim.agent.id, agent.id);
    let second_firing = finish_run(&mut registry, &second_claim.run, 225);
    let second_run = second_firing.run.unwrap();

    assert!(registry.has_automation_firing_for_agent(agent.id).unwrap());

    let first_transcript = crate::upgrade::floor::StoppedSnapshot {
        source: source.clone(),
        snapshot: crate::chat::Snapshot {
            title: Some("First firing transcript".into()),
            exited: true,
            ..Default::default()
        },
        limitation: None,
    };
    registry
        .save_automation_transcript(first_run, agent.id, &first_transcript)
        .unwrap();

    let latest_transcript = crate::upgrade::floor::StoppedSnapshot {
        source: source.clone(),
        snapshot: crate::chat::Snapshot {
            title: Some("Latest firing transcript".into()),
            exited: true,
            ..Default::default()
        },
        limitation: None,
    };
    assert!(
        registry
            .save_latest_automation_transcript(agent.id, &latest_transcript)
            .unwrap()
    );
    assert_eq!(
        registry.automation_transcript(&source).unwrap(),
        Some(latest_transcript.clone())
    );

    // SQLite write failure must fail closed with Err.
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_transcript_update
             BEFORE UPDATE ON main.automation_firings
             BEGIN
                 SELECT RAISE(ABORT, 'fixture transcript write failure');
             END;",
        )
        .unwrap();
    let latest_err = registry
        .save_latest_automation_transcript(agent.id, &latest_transcript)
        .unwrap_err();
    assert!(
        latest_err.contains("fixture transcript write failure"),
        "{latest_err}"
    );
    let exact_err = registry
        .save_automation_transcript(second_run, agent.id, &latest_transcript)
        .unwrap_err();
    assert!(
        exact_err.contains("fixture transcript write failure"),
        "{exact_err}"
    );
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_transcript_update;")
        .unwrap();

    // Once history retention has pruned all firing rows for the agent,
    // has_automation_firing_for_agent and save_latest_automation_transcript
    // both return Ok(false) without wedging close.
    registry
        .finish_automation_release(second_firing.id, &agent, 230)
        .unwrap();
    registry
        .db
        .execute(
            "DELETE FROM automation_firings WHERE json_extract(record, '$.agent')=?1",
            [agent.id.to_string()],
        )
        .unwrap();
    assert!(!registry.has_automation_firing_for_agent(agent.id).unwrap());
    assert!(
        !registry
            .save_latest_automation_transcript(agent.id, &latest_transcript)
            .unwrap()
    );
    assert!(
        registry
            .save_automation_transcript(second_run, agent.id, &latest_transcript)
            .is_err()
    );
}

#[test]
fn a_fresh_automation_replaces_its_previous_pane_every_run() {
    use crate::{
        agent_execution::HostedSession,
        model::{CardId, CardKind},
        workspace_model::views::{Change, Pane},
    };
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let neighbor = CardId::new();
    let mut previous = None;
    let mut first = None;
    let mut first_channel = None;
    for index in 0..=8 {
        let now = 200 + (index as u64) * 50;
        let claim = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                now,
            )
            .unwrap();
        let accepted = claim.accepted.expect("the next firing was admitted");
        let agent = bind_fixture_agent(&mut registry, &accepted.agent);
        let card = CardId::from_uuid(agent.id.as_uuid());
        let Some(HostedSession::Chat(source)) = &agent.session else {
            panic!("expected the hosted chat");
        };
        let channel = agent.channel().unwrap();
        assert_eq!(*first_channel.get_or_insert(channel), channel);
        registry.discard_execution_delta().unwrap();
        let replaced = registry
            .publish_automation_dispatch(agent.id, accepted.run.id)
            .unwrap()
            .unwrap();
        if let Some((old_card, old_source)) = previous.replace((card, source.clone())) {
            assert_eq!(replaced, [old_source]);
            assert!(registry.pane_view(old_card).unwrap().is_none());
            let view = registry.pane_view(card).unwrap().unwrap();
            assert_eq!(
                view.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
                [card, neighbor],
            );
            assert!(!view.retired.contains(&old_card));
            let (_, effects) = registry.execution_delta().unwrap();
            assert_eq!(effects.views.len(), 1);
            assert!(effects.closed.is_empty());
            assert_eq!(
                effects.removed_agents,
                [crate::model::AgentId::from_uuid(old_card.as_uuid())]
            );
        } else {
            assert!(replaced.is_empty());
            let scope = agent.placement.clone();
            registry
                .apply(&crate::workspace_model::ModelEdit::ChangeView {
                    expected_revision: registry.view_revision(&scope).unwrap(),
                    scope,
                    operation: Uuid::new_v4(),
                    change: Change::Insert {
                        pane: Pane {
                            id: neighbor,
                            title: "Neighbor".into(),
                            user_title: None,
                            agent_title: None,
                            pending_terminal_start: false,
                            width_fraction: 0.5,
                            scope: None,
                            kind: CardKind::Browser(crate::model::BrowserSession {
                                id: crate::model::BrowserId::new(),
                                current_url: "https://example.com".parse().unwrap(),
                                history: Vec::new(),
                                history_index: 0,
                                scroll_x: 0.,
                                scroll_y: 0.,
                                fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
                            }),
                        },
                        before: None,
                    },
                })
                .unwrap();
            let pane = registry.pane_view(card).unwrap().unwrap().panes.remove(0);
            first = Some((claim.firing.id, agent.id, source.clone(), pane));
        }
        assert_eq!(registry.workspace_agents().unwrap().len(), 1);
        assert_eq!(registry.workspace_agents().unwrap()[0].id, agent.id);
        assert_eq!(registry.agent_labels().unwrap()[0].0, agent.id);
        assert_eq!(registry.agent_labels().unwrap().len(), 1);
        let firing = finish_run(&mut registry, &accepted.run, now + 5);
        registry
            .stop_agent_process(agent.session.as_ref().unwrap(), now + 21)
            .unwrap();
        registry
            .finish_automation_release(firing.id, &agent, now + 22)
            .unwrap();
        if index == 0 {
            registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        }
    }

    let (firing, agent, source, first_pane) = first.unwrap();
    let stale = registry
        .apply_delta(&ModelEdit::SeedView {
            scope: registry.agent(agent).unwrap().placement,
            panes: vec![first_pane],
            closed: vec![],
        })
        .unwrap();
    assert!(!stale.changed);
    assert_eq!(stale.receipt.effects.removed_agents, [agent]);
    assert!(stale.receipt.effects.closed.is_empty());
    let detail = registry.automation_run_detail(firing).unwrap();
    assert_eq!(
        detail.agent.unwrap().session,
        Some(HostedSession::Chat(source.clone()))
    );
    let reopened = registry
        .open_automation_pane(agent, &HostedSession::Chat(source.clone()))
        .unwrap();
    assert_eq!(reopened.kind, CardKind::Chat(source));
    assert!(
        registry
            .workspace_agents()
            .unwrap()
            .iter()
            .any(|row| row.id == agent)
    );

    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            10_000,
        )
        .unwrap()
        .accepted
        .unwrap();
    let next_agent = bind_fixture_agent(&mut registry, &next.agent);
    let (_, latest_source) = previous.unwrap();
    assert_eq!(
        registry
            .publish_automation_dispatch(next_agent.id, next.run.id)
            .unwrap(),
        Some(vec![latest_source])
    );
    let view = registry.pane_view(reopened.id).unwrap().unwrap();
    assert!(view.panes.contains(&reopened));
}

/// One saved by a version that could keep runs out of the window is shown too,
/// in one pane for as long as its runs go on in one conversation.
#[test]
fn every_run_is_shown_however_its_automation_was_saved() {
    use crate::model::CardId;
    let (mut registry, directory, mut definition) = fixture();
    definition.visibility = Some(Visibility::Headless);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let card = CardId::from_uuid(agent.id.as_uuid());
    let run = firing.run.unwrap();
    // As a version that kept it out left it.
    registry
        .db
        .execute("UPDATE automation_firings SET auto_open=0", [])
        .unwrap();
    assert!(registry.pane_view(card).unwrap().is_none());
    assert!(
        registry
            .publish_automation_dispatch(agent.id, run)
            .unwrap()
            .is_some()
    );
    let shown = registry.pane_view(card).unwrap().unwrap();
    assert_eq!(shown.scope, agent.placement);
    assert_eq!(shown.panes.len(), 1);
    // Being shown hands nothing to the person.
    assert!(!registry.automation_chat_detached(agent.id).unwrap());
    assert!(!registry.agent_is_interactive(agent.id).unwrap());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    assert_eq!(registry.pane_view(card).unwrap().unwrap(), shown);
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let (_, next, run) = started_run(&mut registry, &automation, 300);
    assert_eq!(next.id, agent.id);
    assert!(
        registry
            .publish_automation_dispatch(next.id, run.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(registry.pane_view(card).unwrap().unwrap(), shown);
}

/// Claims a run of `automation` that its provider has started.
fn started_run(
    registry: &mut Registry,
    automation: &Automation,
    now: u64,
) -> (
    Uuid,
    crate::agent_execution::Agent,
    crate::agent_execution::Run,
) {
    let claim = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            now,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    let agent = if accepted.agent.session.is_some() {
        accepted.agent
    } else {
        bind_fixture_agent(registry, &accepted.agent)
    };
    let run = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            crate::agent_execution::Update::Started {
                provider_key: format!("turn-{now}"),
            },
            now + 1,
        )
        .unwrap();
    (claim.firing.id, agent, run)
}

/// Ends `run` and mirrors its result to its firing, as the scheduler does.
fn succeed_run(registry: &mut Registry, run: &crate::agent_execution::Run, now: u64) {
    registry
        .update_agent_run(
            run.id,
            run.revision,
            crate::agent_execution::Update::Finished {
                state: crate::agent_execution::State::Succeeded,
                result: Default::default(),
            },
            now,
        )
        .unwrap();
    registry.reconcile_automation_run(run.id, now + 1).unwrap();
}

/// Releases take turns on a store, and one that is older knows less of what
/// the records say.
/// Releases take turns on a store, and one that is older knows less of what
/// the records say.
#[test]
fn a_run_its_agent_and_its_automation_keep_what_a_later_release_saved() {
    use crate::agent_execution::State;
    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let (firing, agent, run) = started_run(&mut registry, &automation, 200);
    let rows = [
        (
            "automations",
            automation.id.to_string(),
            "$.definition.agent",
        ),
        ("automation_firings", firing.to_string(), "$.trigger.manual"),
        ("agents", agent.id.to_string(), "$.spec"),
        ("agent_runs", run.id.to_string(), "$.result"),
    ];
    for (table, id, inside) in &rows {
        let changed = registry
            .db
            .execute(
                &format!(
                    "UPDATE {table} SET record=json_set(record,'$.later','top','{inside}.later','inside')
                     WHERE id=?1"
                ),
                [id],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    succeed_run(&mut registry, &run, 210);
    let source = agent.session.as_ref().unwrap();
    assert!(registry.retire_agent_process(source, 220).unwrap());
    let agent = registry.agent(agent.id).unwrap();
    registry
        .finish_automation_release(firing, &agent, 230)
        .unwrap();

    assert!(agent.closed);
    assert_eq!(registry.agent_run(run.id).unwrap().state, State::Succeeded);
    assert_eq!(
        registry.automation_firing(firing).unwrap().state,
        FiringState::Succeeded
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        None
    );
    for (table, id, inside) in &rows {
        let kept: (Option<String>, Option<String>) = registry
            .db
            .query_row(
                &format!(
                    "SELECT json_extract(record,'$.later'),json_extract(record,'{inside}.later')
                     FROM {table} WHERE id=?1"
                ),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kept, (Some("top".into()), Some("inside".into())), "{table}");
    }
}

/// It is never due here either, and stays as it was saved.
#[test]
fn an_automation_that_cannot_be_read_hides_no_other() {
    let (mut registry, _directory, definition) = fixture();
    let [later, other] = [(); 2].map(|()| {
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        enable_fixture(&mut registry, &created)
    });
    registry
        .db
        .execute(
            "UPDATE automations SET next_due_ms=1,
                 record=json_set(record,'$.definition.agent.provider','Later'),
                 summary=json_set(summary,'$.provider','Later') WHERE id=?1",
            [later.id.to_string()],
        )
        .unwrap();
    let listed = registry.automations(None, 1).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, other.id);
    let due = registry.due_automations(60_000, 1).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, other.id);
    assert_eq!(registry.next_automation_deadline(0).unwrap(), Some(60_000));
    assert!(registry.automation(later.id).is_err());
}

/// Waking the scheduler shows a waiting run again only where nothing is there
/// yet: one the person ended stays ended, and one they opened is theirs.
#[test]
fn a_waiting_run_the_person_ended_or_opened_stays_that_way() {
    use crate::{agent_execution::Update, model::CardId, workspace_model::views::Change};
    for opened in [false, true] {
        let (mut registry, _directory, definition) = fixture();
        let automation = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let (_, agent, run) = started_run(&mut registry, &automation, 200);
        let card = CardId::from_uuid(agent.id.as_uuid());
        assert!(
            registry
                .publish_automation_dispatch(agent.id, run.id)
                .unwrap()
                .is_some()
        );
        registry
            .update_agent_run(run.id, run.revision, Update::Waiting, 210)
            .unwrap();
        if opened {
            registry
                .open_automation_pane(agent.id, agent.session.as_ref().unwrap())
                .unwrap();
        } else {
            // End chat; closing the tab changes nothing here.
            let view = registry.pane_view(card).unwrap().unwrap();
            registry
                .apply(&ModelEdit::ChangeView {
                    scope: view.scope,
                    expected_revision: view.revision,
                    operation: Uuid::new_v4(),
                    change: Change::Remove { id: card },
                })
                .unwrap();
        }
        assert!(
            registry
                .publish_automation_dispatch(agent.id, run.id)
                .unwrap()
                .is_none()
        );
        assert_eq!(registry.pane_view(card).unwrap().is_some(), opened);
    }
}

/// Claims the next run of `automation`, which a person asks for.
fn next_run(
    registry: &mut Registry,
    automation: &Automation,
    now: u64,
) -> crate::agent_execution::Accepted {
    let automation = registry.automation(automation.id).unwrap();
    registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            now,
        )
        .unwrap()
        .accepted
        .unwrap()
}

/// Opening the chat an automation goes on in keeps it in the workspace, and
/// with the automation. A run's own chat becomes the person's.
#[test]
fn opening_an_automations_chat_takes_only_that_of_a_fresh_run() {
    use crate::{agent_execution::Origin, model::CardId};
    for (visibility, session_mode) in [
        (Visibility::Headfull, SessionMode::Reuse),
        (Visibility::Headless, SessionMode::Reuse),
        (Visibility::Headfull, SessionMode::Fresh),
    ] {
        let reuse = session_mode == SessionMode::Reuse;
        let (mut registry, directory, mut definition) = fixture();
        definition.visibility = Some(visibility);
        definition.session_mode = session_mode;
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        registry
            .publish_automation_dispatch(agent.id, firing.run.unwrap())
            .unwrap();
        let source = agent.session.as_ref().unwrap();
        let card = CardId::from_uuid(agent.id.as_uuid());
        let opened = registry.open_automation_pane(agent.id, source).unwrap();
        assert_eq!(
            registry.open_automation_pane(agent.id, source).unwrap(),
            opened
        );
        assert!(!registry.agent_is_interactive(agent.id).unwrap());
        if !reuse {
            registry.stop_agent_process(source, 225).unwrap();
        }
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();
        drop(registry);

        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let next = next_run(&mut registry, &automation, 300);
        assert_eq!(next.agent.id == agent.id, reuse);
        assert_eq!(registry.pane_view(card).unwrap().unwrap().panes, [opened]);
        assert_eq!(registry.automation_chat_detached(agent.id), Ok(!reuse));
        let model = registry.model().unwrap();
        let shown = model.agents.iter().find(|item| item.id == agent.id);
        assert_eq!(shown.unwrap().origin == Origin::User, !reuse);
    }
}

/// What a chat ran with before a person set anything in it.
fn before_use() -> RanWith {
    RanWith {
        permission_mode: Some("manual".into()),
        model: Some("resolved-model".into()),
        reasoning_effort: Some("high".into()),
        fast: Some(false),
        account: None,
    }
}

/// A run in a chat a person wrote in may be sent only once the chat was opened
/// again for it, with what the automation is defined to run with.
#[test]
fn an_automation_goes_on_in_the_chat_a_person_wrote_in() {
    let (mut registry, directory, mut definition) = fixture();
    definition.agent.permission_mode = Some("plan".into());
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();

    registry
        .claim_chat_interaction(&agent, &before_use(), 240)
        .unwrap();
    // What they set since isn't what it ran with before.
    let widened = RanWith {
        permission_mode: Some("bypassPermissions".into()),
        model: Some("another-model".into()),
        ..before_use()
    };
    registry
        .claim_chat_interaction(&agent, &widened, 250)
        .unwrap();
    assert!(registry.automation_keeps_chat(&agent).unwrap());
    assert!(registry.person_uses_kept_chat(&agent).unwrap());
    assert!(!registry.automation_chat_detached(agent.id).unwrap());
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let next = next_run(&mut registry, &automation, 300);
    assert_eq!(next.agent.id, agent.id);
    let with = RanWith {
        permission_mode: Some("plan".into()),
        ..before_use()
    };
    assert_eq!(
        registry.run_puts_chat_back(&next.agent, next.run.id),
        Ok(Some(PutBack::To(with.clone())))
    );
    let authorized = |registry: &Registry| {
        registry
            .agent_dispatch_is_authorized(agent.id, next.run.id)
            .unwrap()
    };
    assert!(!authorized(&registry), "the chat has what the person set");

    registry
        .open_chat_as_defined(agent.id, next.run.id, &with)
        .unwrap();
    assert!(authorized(&registry));
    assert_eq!(
        registry.agent_chosen_mode(agent.id).unwrap().as_deref(),
        Some("plan")
    );
    // They write once more before it was sent.
    registry
        .claim_chat_interaction(&agent, &widened, 310)
        .unwrap();
    assert!(!authorized(&registry));
    registry.chat_goes_on_as_defined(next.run.id).unwrap();
    assert!(registry.person_uses_kept_chat(&agent).unwrap());

    registry
        .open_chat_as_defined(agent.id, next.run.id, &with)
        .unwrap();
    registry.chat_goes_on_as_defined(next.run.id).unwrap();
    assert!(!registry.person_uses_kept_chat(&agent).unwrap());
    assert!(!registry.agent_is_interactive(agent.id).unwrap());
    assert!(authorized(&registry));
}

/// What a person allows as they answer a run must not hold for the next one,
/// though they took nothing over.
#[test]
fn an_answer_alone_has_the_chat_opened_again_for_the_next_run() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .note_person_use(agent.id, &before_use(), 215)
        .unwrap();
    assert!(!registry.agent_is_interactive(agent.id).unwrap());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let next = next_run(&mut registry, &automation, 300);
    assert_eq!(next.agent.id, agent.id);
    assert!(
        !registry
            .agent_dispatch_is_authorized(agent.id, next.run.id)
            .unwrap()
    );
}

/// Where the chat can't be put back, the person who wrote in it keeps it and
/// the next run starts one.
#[test]
fn a_chat_that_cannot_be_put_back_becomes_the_persons() {
    // Its permission mode is neither defined nor known, so nothing says what a
    // run may do there.
    let (mut registry, _directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    assert!(
        registry
            .claim_chat_interaction(&agent, &RanWith::default(), 240)
            .unwrap()
    );
    assert!(registry.automation_chat_detached(agent.id).unwrap());
    let next = next_run(&mut registry, &automation, 300);
    assert_ne!(next.agent.id, agent.id);

    // They moved it to another account. Opening it again has its agent name the
    // one it was on, which is no move.
    let (mut registry, directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    registry
        .claim_chat_interaction(&agent, &before_use(), 240)
        .unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    let moved = crate::account::Account::linked(
        Provider::Claude,
        Uuid::new_v4(),
        directory.path().join("another-account"),
    );
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE agents SET record=json_set(record,'$.spec.account',json(?2)) WHERE id=?1",
            rusqlite::params![
                agent.id.to_string(),
                serde_json::to_string(&moved.id()).unwrap()
            ],
        )
        .unwrap();
    let mut registry = Registry::at(&path).unwrap();
    let next = next_run(&mut registry, &automation, 300);
    assert_ne!(next.agent.id, agent.id);
    assert!(registry.automation_chat_detached(agent.id).unwrap());
    assert!(!registry.agent(agent.id).unwrap().closed);
}

/// Going to a chat whose automation is paused over a problem settles that, and
/// the next run starts anew.
#[test]
fn writing_in_the_chat_of_a_blocked_automation_takes_it() {
    let (mut registry, _directory, definition) = fixture();
    let (_, firing, agent) = completed_run(&mut registry, definition);
    registry
        .block_automation_release(firing.id, "It crashed twice".into(), 225)
        .unwrap();
    assert!(
        registry
            .claim_chat_interaction(&agent, &before_use(), 240)
            .unwrap()
    );
    assert!(registry.automation_chat_detached(agent.id).unwrap());
}

/// A chat taken over under a version that gave it to the person stays theirs.
#[test]
fn a_chat_taken_before_stays_the_persons() {
    let (mut registry, directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO automation_detached_agents(agent) VALUES(?1)",
        [agent.id.to_string()],
    )
    .unwrap();
    db.execute(
        "UPDATE automations SET record=json_set(record,'$.reuse_agent',NULL) WHERE id=?1",
        [automation.id.to_string()],
    )
    .unwrap();
    drop(db);
    let mut registry = Registry::at(&path).unwrap();
    registry
        .claim_chat_interaction(&agent, &before_use(), 240)
        .unwrap();
    assert!(!registry.automation_keeps_chat(&agent).unwrap());
    assert!(!registry.person_uses_kept_chat(&agent).unwrap());
    let next = next_run(&mut registry, &automation, 300);
    assert_ne!(next.agent.id, agent.id);
}

/// Saves the read-only attachment a window opened under a later daemon, while
/// the agent still names the process that ran.
fn save_reader(registry: &mut Registry, card: crate::model::CardId) {
    use crate::{
        model::{CardKind, HostSessionProof},
        workspace_model::views::Change,
    };
    let view = registry.pane_view(card).unwrap().unwrap();
    let before = view.panes.into_iter().find(|pane| pane.id == card).unwrap();
    let mut pane = before.clone();
    let CardKind::Chat(reader) = &mut pane.kind else {
        unreachable!("the run pane holds a chat");
    };
    reader.proof = Some(HostSessionProof {
        host_session_id: "restarted-daemon".into(),
        boot_id: "new-boot".into(),
        host_incarnation: "new-incarnation".into(),
    });
    reader.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    registry
        .apply(&ModelEdit::ChangeView {
            scope: view.scope,
            expected_revision: view.revision,
            operation: Uuid::new_v4(),
            change: Change::Update { before, pane },
        })
        .unwrap();
}

#[test]
fn reordering_takes_over_only_the_explicitly_opened_run_pane() {
    use crate::{
        agent_execution::HostedSession,
        model::{CardId, CardKind, TerminalId},
        workspace_model::views::{self, Change, Pane},
    };

    for (drag_run, saved_reader) in [(true, false), (false, false), (true, true), (false, true)] {
        let (mut registry, _directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.visibility = Some(Visibility::Headfull);
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let run_pane = CardId::from_uuid(agent.id.as_uuid());
        let source = agent.session.as_ref().unwrap();
        registry
            .publish_automation_dispatch(agent.id, firing.run.unwrap())
            .unwrap();
        registry.stop_agent_process(source, 225).unwrap();
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap();

        let HostedSession::Chat(mut session) = source.clone() else {
            panic!("expected the run's chat");
        };
        session.id = TerminalId::new();
        let ordinary = Pane {
            id: CardId::new(),
            title: "Ordinary chat".into(),
            kind: CardKind::Chat(session),
            ..registry
                .pane_view(run_pane)
                .unwrap()
                .unwrap()
                .panes
                .remove(0)
        };
        let scope = agent.placement.clone();
        registry
            .apply(&ModelEdit::ChangeView {
                expected_revision: registry.view_revision(&scope).unwrap(),
                scope: scope.clone(),
                operation: Uuid::new_v4(),
                change: Change::Insert {
                    pane: ordinary.clone(),
                    before: (!drag_run).then_some(run_pane),
                },
            })
            .unwrap();

        if saved_reader {
            save_reader(&mut registry, run_pane);
        }

        // The UI claims the actual dragged run before sending its layout.
        if drag_run {
            registry.open_automation_pane(agent.id, source).unwrap();
        }
        let view = registry.pane_view(run_pane).unwrap().unwrap();
        let mut desired = view.panes.clone();
        desired.swap(0, 1);
        let changes = views::changes(&view.panes, &desired);
        let (dragged, neighbor) = if drag_run {
            (run_pane, ordinary.id)
        } else {
            (ordinary.id, run_pane)
        };
        assert_eq!(
            changes,
            [Change::Move {
                id: neighbor,
                before: Some(dragged),
            }]
        );
        registry
            .apply(&ModelEdit::ChangeView {
                scope,
                expected_revision: view.revision,
                operation: Uuid::new_v4(),
                change: changes.into_iter().next().unwrap(),
            })
            .unwrap();
        assert_eq!(
            registry.automation_chat_detached(agent.id).unwrap(),
            drag_run
        );
        assert_eq!(
            registry.pane_view(run_pane).unwrap().unwrap().panes,
            desired
        );

        let next = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap()
            .accepted
            .unwrap();
        let next_agent = bind_fixture_agent(&mut registry, &next.agent);
        let replaced = registry
            .publish_automation_dispatch(next_agent.id, next.run.id)
            .unwrap()
            .unwrap();
        assert_eq!(replaced.is_empty(), drag_run);
        assert_eq!(registry.pane_view(run_pane).unwrap().is_some(), drag_run);
        let view = registry.pane_view(ordinary.id).unwrap().unwrap();
        assert!(view.panes.contains(&ordinary));
        assert!(
            view.panes
                .iter()
                .any(|pane| pane.id.as_uuid() == next_agent.id.as_uuid())
        );
    }
}

/// A daemon restart leaves the run's pane with the transcript a window read
/// from it. The computer restarting after that must not take the reader for a
/// conversation that went on, or opening the run would start its provider.
#[test]
fn a_finished_run_read_after_a_restart_stays_finished_over_a_reboot() {
    use crate::{
        agent_execution::HostedSession,
        chat::NativeContinuity,
        model::{BootId, CardId, CardKind, HostSessionProof},
        workspace_model::views::{Change, ManagedDisplayIndex},
    };

    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let source = agent.session.clone().unwrap();
    registry
        .publish_automation_dispatch(agent.id, firing.run.unwrap())
        .unwrap();
    registry.stop_agent_process(&source, 225).unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let HostedSession::Chat(ran) = &source else {
        panic!("expected the run's chat");
    };
    let mut reader = ran.clone();
    reader.proof = Some(HostSessionProof {
        host_session_id: "restarted-daemon".into(),
        boot_id: ran.proof.as_ref().unwrap().boot_id.clone(),
        host_incarnation: "restarted-incarnation".into(),
    });
    reader.native_continuity = NativeContinuity::ReconnectOnly;
    let card = CardId::from_uuid(agent.id.as_uuid());
    let view = registry.pane_view(card).unwrap().unwrap();
    let before = view.panes.into_iter().find(|pane| pane.id == card).unwrap();
    let mut pane = before.clone();
    pane.kind = CardKind::Chat(reader);
    registry
        .apply(&ModelEdit::ChangeView {
            scope: agent.placement.clone(),
            expected_revision: view.revision,
            operation: Uuid::new_v4(),
            change: Change::Update { before, pane },
        })
        .unwrap();

    let after_reboot = BootId::new("after-the-reboot");
    assert_eq!(registry.adopt_reopened_panes(&after_reboot).unwrap(), 0);
    assert!(registry.agent_process_ended(agent.id).unwrap());
    let agent = registry.agent(agent.id).unwrap();
    assert_eq!(agent.session, Some(source));
    let pane = registry
        .pane_view(card)
        .unwrap()
        .unwrap()
        .panes
        .into_iter()
        .find(|pane| pane.id == card)
        .unwrap();
    let model = registry.model().unwrap();
    assert!(
        ManagedDisplayIndex::new(&model).permits_projection(&agent, &pane),
        "the run can still be read"
    );
}

#[test]
fn taking_control_before_a_fresh_run_finishes_preserves_the_next_deadline() {
    use crate::agent_execution::Origin;
    let (mut registry, _, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let due = Occurrence {
        due_ms: 300,
        local: "fixture deadline".into(),
    };
    let automation = registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(due.clone()),
            true,
            101,
        )
        .unwrap();
    let accepted = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap()
        .accepted
        .unwrap();
    let agent = bind_fixture_agent(&mut registry, &accepted.agent);
    registry
        .publish_automation_dispatch(agent.id, accepted.run.id)
        .unwrap();
    registry.discard_execution_delta().unwrap();
    assert!(
        registry
            .claim_chat_interaction(&agent, &RanWith::default(), 203)
            .unwrap()
    );
    let detail = registry.automation_detail_for_run(accepted.run.id).unwrap();
    assert!(detail.firing.state.is_active());
    assert!(detail.chat_detached);
    let (_, effects) = registry.execution_delta().unwrap();
    assert!(
        effects
            .agents
            .iter()
            .any(|agent| agent.origin == Origin::User)
    );
    let firing = finish_run(&mut registry, &accepted.run, 205);
    registry
        .block_automation_release(firing.id, "stale cleanup failure".into(), 225)
        .unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let scheduled = registry.automation(automation.id).unwrap();
    assert!(scheduled.enabled && scheduled.blocked.is_none() && scheduled.active_firing.is_none());
    assert_eq!(scheduled.next.as_ref(), Some(&due));
    assert!(!registry.agent(agent.id).unwrap().closed);
    assert!(!registry.agent_process_ended(agent.id).unwrap());

    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            Some(&due),
            crate::automations::Trigger::Scheduled {
                occurrence: due.clone(),
            },
            Some(Occurrence {
                due_ms: 400,
                local: "following deadline".into(),
            }),
            false,
            None,
            300,
        )
        .unwrap()
        .accepted
        .unwrap();
    assert_ne!(next.agent.id, agent.id);
    let next_agent = bind_fixture_agent(&mut registry, &next.agent);
    assert!(
        registry
            .publish_automation_dispatch(next_agent.id, next.run.id)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let view = registry
        .pane_view(crate::model::CardId::from_uuid(agent.id.as_uuid()))
        .unwrap()
        .unwrap();
    assert_eq!(view.panes.len(), 2);
}

#[test]
fn moving_a_fresh_automation_chat_keeps_it_in_its_destination_across_firings() {
    for saved_reader in [false, true] {
        moves_across_firings(saved_reader);
    }
}

fn moves_across_firings(saved_reader: bool) {
    use crate::{
        agent_execution::Origin,
        model::{CardId, ChannelId},
        workspace_model::views::{Change, Scope},
    };
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let card = CardId::from_uuid(agent.id.as_uuid());
    registry
        .publish_automation_dispatch(agent.id, firing.run.unwrap())
        .unwrap();
    registry
        .stop_agent_process(agent.session.as_ref().unwrap(), 225)
        .unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let destination = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: destination,
            repository: directory.path().into(),
            title: "Keep this chat".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    if saved_reader {
        save_reader(&mut registry, card);
    }
    let source = registry.pane_view(card).unwrap().unwrap();
    let applied = registry
        .apply(&ModelEdit::ChangeView {
            scope: source.scope,
            expected_revision: source.revision,
            operation: Uuid::new_v4(),
            change: Change::Transfer {
                id: card,
                destination: Scope::Channel(destination),
                before: None,
            },
        })
        .unwrap();
    assert!(
        applied
            .effects
            .agents
            .iter()
            .any(|item| item.id == agent.id && item.origin == Origin::User)
    );
    assert!(registry.agent_process_ended(agent.id).unwrap());
    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap()
        .accepted
        .unwrap();
    let next_agent = bind_fixture_agent(&mut registry, &next.agent);
    assert!(
        registry
            .publish_automation_dispatch(next_agent.id, next.run.id)
            .unwrap()
            .unwrap()
            .is_empty()
    );
    let moved = registry.pane_view(card).unwrap().unwrap();
    assert_eq!(moved.scope, Scope::Channel(destination));
    assert_eq!(moved.panes, source.panes);
    assert_eq!(
        registry.automation(automation.id).unwrap().channel,
        agent.channel()
    );
}

#[test]
fn a_reader_of_a_run_whose_end_is_not_recorded_does_not_move() {
    use crate::{
        model::{CardId, ChannelId},
        workspace_model::views::{Change, Scope},
    };
    let (mut registry, directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    definition.visibility = Some(Visibility::Headfull);
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let card = CardId::from_uuid(agent.id.as_uuid());
    registry
        .publish_automation_dispatch(agent.id, firing.run.unwrap())
        .unwrap();
    save_reader(&mut registry, card);
    let destination = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: destination,
            repository: directory.path().into(),
            title: "Elsewhere".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let source = registry.pane_view(card).unwrap().unwrap();
    let refused = registry
        .apply(&ModelEdit::ChangeView {
            scope: source.scope.clone(),
            expected_revision: source.revision,
            operation: Uuid::new_v4(),
            change: Change::Transfer {
                id: card,
                destination: Scope::Channel(destination),
                before: None,
            },
        })
        .unwrap_err();
    assert!(
        refused.contains("The agent pane changed process"),
        "{refused}"
    );
    assert_eq!(
        registry.pane_view(card).unwrap().unwrap().scope,
        source.scope
    );
}

#[test]
fn explicit_automation_open_preserves_the_agents_newer_conversation_identity() {
    use crate::{agent_execution::HostedSession, model::CardKind};
    let (mut registry, _directory, definition) = fixture();
    let (_, _, agent) = completed_run(&mut registry, definition);
    let source = agent.session.unwrap();
    let HostedSession::Chat(mut learned) = source.clone() else {
        panic!("expected a native chat");
    };
    learned.launch.session_id = Some("current-thread".into());
    registry
        .bind_agent(
            agent.id,
            Some(&source),
            HostedSession::Chat(learned.clone()),
        )
        .unwrap();

    let opened = registry.open_automation_pane(agent.id, &source).unwrap();
    assert_eq!(opened.kind, CardKind::Chat(learned));
}

/// An agent whose earlier runs an older version kept hidden is shown with its
/// next one, and stays away once the person removed it.
#[test]
fn a_reused_agent_never_shown_opens_once_and_respects_retirement() {
    use crate::{model::CardId, workspace_model::views::Change};
    let (mut registry, directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let card = CardId::from_uuid(agent.id.as_uuid());
    assert!(registry.pane_view(card).unwrap().is_none());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let claim = |registry: &mut Registry, now| {
        registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                now,
            )
            .unwrap()
            .accepted
            .unwrap()
    };
    let next = claim(&mut registry, 300);
    assert_eq!(next.agent.id, agent.id);
    assert!(
        registry
            .publish_automation_dispatch(agent.id, next.run.id)
            .unwrap()
            .is_some()
    );
    assert!(
        registry
            .publish_automation_dispatch(agent.id, next.run.id)
            .unwrap()
            .is_none()
    );
    let view = registry.pane_view(card).unwrap().unwrap();
    assert_eq!(view.panes.len(), 1);

    // A durable user removal must win even if the provider is still
    // running and the next firing reuses its exact identity.
    registry
        .apply(&ModelEdit::ChangeView {
            scope: view.scope,
            expected_revision: view.revision,
            operation: Uuid::new_v4(),
            change: Change::Remove { id: card },
        })
        .unwrap();
    let firing = finish_run(&mut registry, &next.run, 310);
    registry
        .finish_automation_release(firing.id, &agent, 330)
        .unwrap();
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let again = claim(&mut registry, 400);
    assert_eq!(again.agent.id, agent.id);
    assert!(
        registry
            .publish_automation_dispatch(agent.id, again.run.id)
            .unwrap()
            .is_none()
    );
    assert!(registry.pane_view(card).unwrap().is_none());
}

/// Worktree strips take no new pane. An automation placed in the main
/// checkout's strip starts its agents as one placed nowhere does, in a
/// channel it owns and names; one placed in a linked worktree starts them
/// in that worktree's shared channel, which keeps its branch's name.
#[test]
fn an_automation_placed_in_a_worktree_starts_in_its_checkouts_channel() {
    use crate::agent_execution::Placement;
    let (mut registry, directory, mut definition) = fixture();
    definition.agent.target.placement = Some(Placement::Worktree {
        repository: directory.path().into(),
        path: directory.path().into(),
    });
    definition.session_mode = SessionMode::Fresh;
    let (automation, _, agent) = completed_run(&mut registry, definition.clone());
    let owned = agent.channel().expect("a channel of its own");
    assert_eq!(
        registry.automation(automation.id).unwrap().channel,
        Some(owned)
    );
    let model = registry.model().unwrap();
    let channel = model.channels.iter().find(|c| c.id == owned).unwrap();
    assert_eq!(
        (channel.title.as_str(), channel.checkout.as_deref()),
        ("Review daily", None)
    );

    let checkout = crate::workspace_model::CheckoutFixture::new();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: checkout.repository.clone(),
            name: "Repository".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    definition.agent.target = Target {
        repository: checkout.repository.clone(),
        directory: checkout.linked.clone(),
        placement: Some(Placement::Worktree {
            repository: checkout.repository.clone(),
            path: checkout.linked.clone(),
        }),
    };
    let (automation, _, agent) = completed_run(&mut registry, definition);
    let shared = agent.channel().expect("the worktree's channel");
    assert_eq!(
        registry.automation(automation.id).unwrap().channel,
        Some(shared)
    );
    let model = registry.model().unwrap();
    let channel = model.channels.iter().find(|c| c.id == shared).unwrap();
    assert_eq!(channel.title, "feature");
    assert_eq!(channel.checkout.as_deref(), Some(checkout.linked.as_path()));
}

#[test]
fn first_channel_uses_current_name_after_a_rename_during_precheck() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "exit 0".into(),
        timeout_seconds: 5,
    });
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    assert!(claim.accepted.is_none());
    let mut renamed = automation.definition;
    renamed.name = "Current standup name".into();
    registry
        .edit_automation(
            automation.id,
            automation.revision,
            renamed,
            210,
            test_identity(),
        )
        .unwrap();
    let accepted = registry
        .finish_automation_precheck(
            claim.firing.id,
            crate::host::automations::precheck::Outcome::Passed,
            220,
        )
        .unwrap()
        .unwrap();
    let model = registry.model().unwrap();
    let channel = model.channel(accepted.agent.channel().unwrap()).unwrap();
    assert_eq!(channel.title, "Current standup name");
    assert_eq!(
        channel.title_source,
        crate::model::ChannelTitleSource::Manual
    );
}

#[test]
fn a_reused_agent_expires_once_idle_for_its_automations_reuse_time() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Reuse;
    definition.reuse_minutes = Some(1);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let late = u64::MAX / 2;
    // Its run is still being released, so it isn't idle yet.
    assert_eq!(
        registry
            .expired_reuse_agents(None, late, &|_| LiveChat::default())
            .unwrap(),
        (vec![], None)
    );
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let run = registry.latest_agent_run(agent.id).unwrap();
    let expires = run.finished_ms.unwrap() + 60_000;
    assert_eq!(
        registry
            .expired_reuse_agents(None, expires - 1, &|_| LiveChat::default())
            .unwrap(),
        (vec![], Some(expires))
    );
    assert_eq!(
        registry
            .expired_reuse_agents(Some(automation.id), expires, &|_| LiveChat::default())
            .unwrap(),
        (vec![(automation.id, run)], None)
    );
    assert_eq!(
        registry
            .expired_reuse_agents(Some(Uuid::new_v4()), expires, &|_| LiveChat::default())
            .unwrap(),
        (vec![], None)
    );

    // Changing the reuse time keeps the agent, the consent and the
    // schedule; without one the agent is kept for as long as it's open.
    let current = registry.automation(automation.id).unwrap();
    let mut kept = current.definition.clone();
    kept.reuse_minutes = None;
    let edited = registry
        .edit_automation(current.id, current.revision, kept, 300, test_identity())
        .unwrap();
    assert_eq!(edited.reuse_agent, Some(agent.id));
    assert_eq!(edited.execution_revision, current.execution_revision);
    assert_eq!(
        registry
            .expired_reuse_agents(None, late, &|_| LiveChat::default())
            .unwrap(),
        (vec![], None)
    );

    // Nor is one already closed.
    let mut limited = edited.definition.clone();
    limited.reuse_minutes = Some(1);
    registry
        .edit_automation(edited.id, edited.revision, limited, 310, test_identity())
        .unwrap();
    assert_eq!(
        registry
            .expired_reuse_agents(None, late, &|_| LiveChat::default())
            .unwrap()
            .0
            .len(),
        1
    );
    registry.close_agent(&agent.origin, agent.id).unwrap();
    assert_eq!(
        registry
            .expired_reuse_agents(None, late, &|_| LiveChat::default())
            .unwrap(),
        (vec![], None)
    );
}

/// What its provider says of the chat decides, and 30 minutes where it says
/// nothing.
#[test]
fn a_chat_kept_until_its_cache_expires_goes_with_the_cache_or_once_nearly_full() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.keep_chat(KeepsChat::UntilCacheExpires);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let Some(crate::agent_execution::HostedSession::Chat(chat)) = &agent.session else {
        panic!("it has a chat");
    };
    let chat = chat.id;
    let run = registry.latest_agent_run(agent.id).unwrap();
    let finished = run.finished_ms.unwrap();
    let at = |registry: &Registry, now, live: LiveChat| {
        registry
            .expired_reuse_agents(None, now, &|asked| {
                assert_eq!(asked, chat);
                live
            })
            .unwrap()
    };
    let expired = (vec![(automation.id, run.clone())], None);

    let unknown = LiveChat::default();
    let fallback = finished + 30 * 60_000;
    assert_eq!(
        at(&registry, fallback - 1, unknown),
        (vec![], Some(fallback))
    );
    assert_eq!(at(&registry, fallback, unknown), expired);

    // Sooner than that or later, as the provider keeps it.
    for ttl in [5 * 60_000, 60 * 60_000] {
        let cached = LiveChat {
            cache_expires_at: Some(finished + ttl),
            nearly_full: false,
        };
        assert_eq!(
            at(&registry, finished + ttl - 1, cached),
            (vec![], Some(finished + ttl))
        );
        assert_eq!(at(&registry, finished + ttl, cached), expired);
    }
    let full = LiveChat {
        cache_expires_at: Some(finished + 60 * 60_000),
        nearly_full: true,
    };
    assert_eq!(at(&registry, finished, full), expired);

    // A time the person chose goes by nothing else, not even the same 30
    // minutes.
    for minutes in [30, 45] {
        let current = registry.automation(automation.id).unwrap();
        let mut chosen = current.definition.clone();
        chosen.keep_chat(KeepsChat::Minutes(minutes));
        let edited = registry
            .edit_automation(current.id, current.revision, chosen, 300, test_identity())
            .unwrap();
        assert_eq!(edited.definition.keeps_chat(), KeepsChat::Minutes(minutes));
        assert_eq!(edited.reuse_agent, Some(agent.id));
        assert_eq!(edited.execution_revision, automation.execution_revision);
        let expires = finished + u64::from(minutes) * 60_000;
        assert_eq!(
            registry
                .expired_reuse_agents(None, finished, &|_| full)
                .unwrap(),
            (vec![], Some(expires))
        );
    }
}

/// An edit from a window of 0.2.25, which knows only the minutes.
#[test]
fn an_edit_that_says_only_minutes_keeps_a_chat_until_its_cache_expires() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.keep_chat(KeepsChat::UntilCacheExpires);
    let saved = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let mut edit = |change: &dyn Fn(&mut Definition)| {
        let current = registry.automation(saved.id).unwrap();
        let mut json = serde_json::to_value(&current.definition).unwrap();
        json.as_object_mut().unwrap().remove("until_cache_expires");
        let mut sent: Definition = serde_json::from_value(json).unwrap();
        change(&mut sent);
        registry
            .edit_automation(current.id, current.revision, sent, 300, test_identity())
            .unwrap()
            .definition
            .keeps_chat()
    };
    assert_eq!(edit(&|_| ()), KeepsChat::UntilCacheExpires);
    assert_eq!(
        edit(&|sent| sent.prompt.push_str(" Twice.")),
        KeepsChat::UntilCacheExpires
    );
    assert_eq!(
        edit(&|sent| sent.reuse_minutes = Some(60)),
        KeepsChat::Minutes(60)
    );
    assert_eq!(
        edit(&|sent| sent.reuse_minutes = Some(30)),
        KeepsChat::Minutes(30)
    );
    assert_eq!(edit(&|_| ()), KeepsChat::Minutes(30));
    assert_eq!(edit(&|sent| sent.reuse_minutes = None), KeepsChat::Always);
}

/// However often its cache expires, a bot shows its latest chat alone.
#[test]
fn a_chat_that_expired_gives_its_pane_to_the_next_ones() {
    use crate::model::CardId;
    let (mut registry, _directory, mut definition) = fixture();
    definition.visibility = Some(Visibility::Headfull);
    definition.keep_chat(KeepsChat::UntilCacheExpires);
    let automation = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let mut chats = Vec::new();
    for index in 0..12_u64 {
        let now = 1_000 * (index + 1);
        let accepted = registry
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                now,
            )
            .unwrap()
            .accepted
            .unwrap();
        let agent = if chats.contains(&accepted.agent.id) {
            accepted.agent.clone()
        } else {
            chats.push(accepted.agent.id);
            bind_fixture_agent(&mut registry, &accepted.agent)
        };
        registry
            .publish_automation_dispatch(agent.id, accepted.run.id)
            .unwrap();
        let card = CardId::from_uuid(agent.id.as_uuid());
        let view = registry.pane_view(card).unwrap().unwrap();
        assert_eq!(
            view.panes.iter().map(|pane| pane.id).collect::<Vec<_>>(),
            [card],
            "after run {index}"
        );
        let firing = finish_run(&mut registry, &accepted.run, now + 5);
        registry
            .finish_automation_release(firing.id, &agent, now + 20)
            .unwrap();
        // Two runs, then its cache expires before the third.
        if index % 2 == 1 {
            let (expired, _) = registry
                .expired_reuse_agents(None, now + 500, &|_| LiveChat {
                    cache_expires_at: Some(now + 500),
                    nearly_full: false,
                })
                .unwrap();
            assert_eq!(expired.len(), 1);
            registry
                .stop_agent_process(agent.session.as_ref().unwrap(), now + 501)
                .unwrap();
            registry
                .release_expired_reuse(automation.id, agent.id)
                .unwrap();
            // It can still be read until then.
            assert!(registry.pane_view(card).unwrap().is_some());
        }
    }
    assert_eq!(chats.len(), 6);
}

#[test]
fn automation_channel_name_survives_renames_provider_titles_and_subsequent_runs() {
    use crate::model::ChannelTitleSource;
    for mode in [SessionMode::Fresh, SessionMode::Reuse] {
        for custom_title in [None, Some("My standup channel")] {
            let (mut registry, directory, mut definition) = fixture();
            definition.session_mode = mode;
            let (automation, firing, agent) = completed_run(&mut registry, definition);
            let channel = registry
                .model()
                .unwrap()
                .channel(agent.channel().unwrap())
                .unwrap()
                .clone();
            assert_eq!(channel.title, "Review daily");
            assert_eq!(channel.title_source, ChannelTitleSource::Manual);
            let released = if mode == SessionMode::Fresh {
                registry.close_agent(&agent.origin, agent.id).unwrap()
            } else {
                agent.clone()
            };
            registry
                .finish_automation_release(firing.id, &released, 230)
                .unwrap();
            if let Some(title) = custom_title {
                registry
                    .apply(&ModelEdit::RetitleChannel {
                        id: agent.channel().unwrap(),
                        title: title.into(),
                    })
                    .unwrap();
            }
            let mut renamed = automation.definition.clone();
            renamed.name = "Renamed automation".into();
            let renamed = registry
                .edit_automation(
                    automation.id,
                    automation.revision,
                    renamed,
                    240,
                    test_identity(),
                )
                .unwrap();
            let expected_title = custom_title.unwrap_or("Review daily");
            assert_eq!(
                registry
                    .model()
                    .unwrap()
                    .channel(agent.channel().unwrap())
                    .unwrap()
                    .title,
                expected_title
            );
            registry
                .apply(&ModelEdit::SuggestChannelTitle {
                    id: agent.channel().unwrap(),
                    title: "Provider-generated task title".into(),
                    source: ChannelTitleSource::Provider,
                })
                .unwrap();
            let due = Occurrence {
                due_ms: 300,
                local: "2026-09-28T09:00".into(),
            };
            let enabled = registry
                .set_automation_enabled(renamed.id, renamed.revision, Some(due.clone()), true, 250)
                .unwrap();
            drop(registry);
            let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
            let next = registry
                .claim_automation(
                    enabled.id,
                    enabled.execution_revision,
                    Some(&due),
                    crate::automations::Trigger::Scheduled {
                        occurrence: due.clone(),
                    },
                    Some(Occurrence {
                        due_ms: 400,
                        local: "2026-09-29T09:00".into(),
                    }),
                    false,
                    None,
                    300,
                )
                .unwrap()
                .accepted
                .unwrap();
            assert_eq!(next.agent.placement, agent.placement);
            assert_eq!(next.agent.id == agent.id, mode == SessionMode::Reuse);
            let model = registry.model().unwrap();
            assert_eq!(model.channels.len(), 1);
            let channel = model.channel(agent.channel().unwrap()).unwrap();
            assert_eq!(channel.title, expected_title);
            assert_eq!(channel.title_source, ChannelTitleSource::Manual);
        }
    }
}

#[test]
fn moving_a_reused_agent_keeps_the_automations_channel_for_future_agents() {
    use crate::{
        agent_execution::{HostedSession, Placement},
        model::{CardId, CardKind, ChannelId},
        workspace_model::views::{Change, Pane},
    };
    let (mut registry, directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let owned_channel = agent.channel().unwrap();
    let id = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id,
            repository: directory.path().into(),
            title: "User channel".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    let destination = Placement::Channel(id);
    registry
        .apply(&ModelEdit::SeedView {
            scope: destination.clone(),
            panes: vec![],
            closed: vec![],
        })
        .unwrap();
    let pane = Pane {
        id: CardId::from_uuid(agent.id.as_uuid()),
        title: "Reusable agent".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Chat(match agent.session.clone().unwrap() {
            HostedSession::Chat(session) => session,
            _ => unreachable!(),
        }),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: agent.placement.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    registry
        .apply(&ModelEdit::ChangeView {
            expected_revision: registry.view_revision(&agent.placement).unwrap(),
            scope: agent.placement.clone(),
            operation: Uuid::new_v4(),
            change: Change::Transfer {
                id: pane.id,
                destination: destination.clone(),
                before: None,
            },
        })
        .unwrap();
    // Where the person has it is theirs to choose, and the next run goes on
    // there. The automation keeps its own channel for a chat it starts later.
    assert!(!registry.automation_chat_detached(agent.id).unwrap());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let next = next_run(&mut registry, &automation, 300);
    assert_eq!(next.agent.id, agent.id);
    assert_eq!(next.agent.placement, destination);
    let kept = registry.automation(automation.id).unwrap();
    assert_eq!(kept.channel, Some(owned_channel));

    let firing = finish_run(&mut registry, &next.run, 305);
    let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
    registry
        .finish_automation_release(firing.id, &closed, 330)
        .unwrap();
    let next = next_run(&mut registry, &automation, 400);
    assert_ne!(next.agent.id, agent.id);
    assert_eq!(next.agent.channel(), Some(owned_channel));
    let automation = registry.automation(automation.id).unwrap();
    assert_eq!(automation.channel, Some(owned_channel));
    assert_eq!(automation.reuse_agent, Some(next.agent.id));
    let model = registry.model().unwrap();
    assert_eq!(model.channel(owned_channel).unwrap().title, "Review daily");
}

#[test]
fn interactive_takeover_between_idle_receipt_and_release_keeps_the_firing_owned() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Fresh;
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .stop_agent_process(agent.session.as_ref().unwrap(), 225)
        .unwrap();
    registry.claim_agent_interaction(agent.id, None).unwrap();
    assert!(
        registry
            .finish_automation_release(firing.id, &agent, 230)
            .unwrap_err()
            .contains("Interactive")
    );
    assert_eq!(
        registry.automation(automation.id).unwrap().active_firing,
        Some(firing.id)
    );
    let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
    registry
        .finish_automation_release(firing.id, &closed, 240)
        .unwrap();
    assert!(
        registry
            .automation(automation.id)
            .unwrap()
            .active_firing
            .is_none()
    );
}

#[test]
fn closing_an_idle_reused_agent_lets_the_next_firing_start_a_new_one() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    registry.close_agent(&agent.origin, agent.id).unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap();
    assert_eq!(claim.firing.diagnostic, None);
    let accepted = claim.accepted.expect("the next firing starts a new agent");
    assert_ne!(accepted.agent.id, agent.id);
    assert_eq!(accepted.agent.channel(), agent.channel());
    assert_eq!(
        registry.automation(automation.id).unwrap().reuse_agent,
        Some(accepted.agent.id)
    );
}

#[test]
fn removing_the_automations_channel_lets_the_next_firing_open_a_new_one() {
    for mode in [SessionMode::Reuse, SessionMode::Fresh] {
        let (mut registry, _directory, mut definition) = fixture();
        definition.session_mode = mode;
        let (automation, firing, agent) = completed_run(&mut registry, definition);
        let removed = agent.channel().unwrap();
        // Closing the channel's last conversation closes the agent and
        // then removes the channel.
        let closed = registry.close_agent(&agent.origin, agent.id).unwrap();
        registry
            .finish_automation_release(firing.id, &closed, 230)
            .unwrap();
        registry
            .apply(&ModelEdit::DeleteChannel { id: removed })
            .unwrap();
        let claim = registry
            .claim_automation(
                automation.id,
                1,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                300,
            )
            .unwrap();
        assert_eq!(claim.firing.diagnostic, None, "{mode:?}");
        let channel = claim.accepted.unwrap().agent.channel().unwrap();
        assert_ne!(channel, removed);
        assert_eq!(
            registry.automation(automation.id).unwrap().channel,
            Some(channel)
        );
        assert_eq!(
            registry.model().unwrap().channel(channel).unwrap().title,
            automation.definition.name
        );
    }
}

#[test]
fn deleting_an_unseen_reused_agents_channel_rehomes_its_conversation() {
    let (mut registry, directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let removed = agent.channel().unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    // The stale window has no pane to close. It deletes the channel
    // successfully but the scheduler still owns the bound provider.
    registry
        .apply(&ModelEdit::DeleteChannel { id: removed })
        .unwrap();
    drop(registry);

    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let claim = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap();
    assert_eq!(claim.firing.diagnostic, None);
    let accepted = claim.accepted.unwrap();
    assert_eq!(accepted.agent.id, agent.id);
    assert_eq!(accepted.agent.session, agent.session);
    let replacement = accepted.agent.channel().unwrap();
    assert_ne!(replacement, removed);
    let model = registry.model().unwrap();
    assert!(model.channel(removed).is_none());
    assert_eq!(
        model.channel(replacement).unwrap().title,
        automation.definition.name
    );
}

#[test]
fn deleting_a_channel_before_its_automation_pane_is_seen_preserves_the_pane_identity() {
    use crate::model::{CardId, ChannelId};

    let (mut registry, directory, mut definition) = fixture();
    definition.visibility = Some(Visibility::Headfull);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let removed = agent.channel().unwrap();
    let card = CardId::from_uuid(agent.id.as_uuid());
    assert!(
        registry
            .publish_automation_dispatch(agent.id, firing.run.unwrap())
            .unwrap()
            .is_some()
    );
    let pane = registry.pane_view(card).unwrap().unwrap().panes[0].clone();

    let deletion = registry
        .apply_delta(&ModelEdit::DeleteChannel { id: removed })
        .unwrap();
    assert_eq!(deletion.receipt.effects.removed_channels, vec![removed]);
    assert!(deletion.receipt.effects.closed.is_empty());
    assert!(registry.pane_view(card).unwrap().is_none());
    // Until the next firing rehomes it, a stale window cannot seed the
    // withdrawn pane anywhere.
    let surviving = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: surviving,
            repository: directory.path().into(),
            title: "Surviving".into(),
            title_source: Default::default(),
            checkout: None,
        })
        .unwrap();
    registry
        .apply(&ModelEdit::SeedView {
            scope: crate::agent_execution::Placement::Channel(surviving),
            panes: vec![pane],
            closed: vec![],
        })
        .unwrap();
    assert!(registry.pane_view(card).unwrap().is_none());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap()
        .accepted
        .unwrap();
    assert_eq!(next.agent.id, agent.id);
    assert_ne!(next.agent.channel(), Some(removed));
    assert!(
        registry
            .publish_automation_dispatch(next.agent.id, next.run.id)
            .unwrap()
            .is_some()
    );
    let view = registry.pane_view(card).unwrap().unwrap();
    assert_eq!(view.scope, next.agent.placement);
    assert_eq!(view.panes[0].id, card);
}

/// Deleting a channel keeps only a pane the person still had open for
/// the next firing. One they removed first stays closed (#6130).
#[test]
fn a_removed_automation_pane_stays_closed_after_its_channel_is_deleted() {
    use crate::model::CardId;
    use crate::workspace_model::views::Change;

    let (mut registry, _directory, mut definition) = fixture();
    definition.visibility = Some(Visibility::Headfull);
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    let removed = agent.channel().unwrap();
    let card = CardId::from_uuid(agent.id.as_uuid());
    assert!(
        registry
            .publish_automation_dispatch(agent.id, firing.run.unwrap())
            .unwrap()
            .is_some()
    );
    let view = registry.pane_view(card).unwrap().unwrap();
    registry
        .apply(&ModelEdit::ChangeView {
            scope: view.scope,
            expected_revision: view.revision,
            operation: Uuid::new_v4(),
            change: Change::Remove { id: card },
        })
        .unwrap();
    registry
        .apply_delta(&ModelEdit::DeleteChannel { id: removed })
        .unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let next = registry
        .claim_automation(
            automation.id,
            automation.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap()
        .accepted
        .unwrap();
    assert_eq!(next.agent.id, agent.id);
    assert_ne!(next.agent.channel(), Some(removed));
    assert!(
        registry
            .publish_automation_dispatch(next.agent.id, next.run.id)
            .unwrap()
            .is_none()
    );
    assert!(registry.pane_view(card).unwrap().is_none());
}

#[test]
fn changing_launch_or_removing_definition_cannot_orphan_an_idle_reused_provider() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, firing, agent) = completed_run(&mut registry, definition.clone());
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let mut changed = definition;
    changed.agent.model = Some("another-model".into());
    assert!(
        registry
            .edit_automation(automation.id, 1, changed.clone(), 240, test_identity())
            .is_err()
    );
    assert!(registry.remove_automation(automation.id, 1, 240).is_err());
    registry.close_agent(&agent.origin, agent.id).unwrap();
    let updated = registry
        .edit_automation(automation.id, 1, changed, 250, test_identity())
        .unwrap();
    assert!(updated.reuse_agent.is_none());
    registry
        .remove_automation(automation.id, updated.revision, 260)
        .unwrap();
    assert!(registry.automation(automation.id).is_err());
    let historical = registry.automation_run_detail(firing.id).unwrap();
    assert_eq!(historical.firing.id, firing.id);
    assert_eq!(historical.firing.state, FiringState::Succeeded);
    assert_eq!(historical.definition, automation.definition);
}

#[test]
fn interrupted_execution_pauses_and_cannot_be_cleared_by_definition_edit() {
    use crate::agent_execution::{State, Update};
    let (mut registry, _directory, definition) = fixture();
    let automation = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let claimed = registry
        .claim_automation(
            automation.id,
            1,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let run = claimed.accepted.unwrap().run;
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            210,
        )
        .unwrap();
    registry.reconcile_automation_run(run.id, 220).unwrap();
    let paused = registry.automation(automation.id).unwrap();
    assert!(!paused.enabled);
    assert!(paused.next.is_none());
    assert!(paused.blocked.is_some());
    assert_eq!(paused.active_firing, Some(claimed.firing.id));
    let mut changed = definition;
    changed.prompt = "Another operation".into();
    assert!(
        registry
            .edit_automation(
                automation.id,
                paused.revision,
                changed,
                230,
                test_identity()
            )
            .is_err()
    );
    assert!(
        registry
            .remove_automation(automation.id, paused.revision, 230)
            .is_err()
    );
    assert!(
        registry
            .claim_automation(
                automation.id,
                paused.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4()
                },
                None,
                true,
                None,
                230
            )
            .is_err()
    );
}
#[test]
fn automation_lifecycle_audit_is_atomic_revision_fenced_private_and_read_only() {
    use crate::automations::{LifecycleActor, LifecycleCause};
    let (mut registry, _directory, mut definition) = fixture();
    definition.prompt = "PRIVATE_PROMPT_SHOULD_NOT_ENTER_AUDIT".into();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let page = registry.automation_audit(created.id, None, 100).unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].cause, LifecycleCause::Created);
    assert!(!page.earlier_events_unavailable);
    let enabled = registry
        .set_automation_enabled(
            created.id,
            1,
            Some(Occurrence {
                due_ms: 1_000,
                local: "next".into(),
            }),
            true,
            200,
        )
        .unwrap();
    let mut other = registry.execution_connection().unwrap();
    assert!(
        other
            .set_automation_enabled(created.id, 1, None, false, 201)
            .is_err()
    );
    let page = registry.automation_audit(created.id, None, 100).unwrap();
    assert_eq!(
        page.events.len(),
        2,
        "stale writer must not fabricate an audit row"
    );
    assert_eq!(page.events[0].revision, enabled.revision);
    assert_eq!(page.events[0].actor, LifecycleActor::UserManagement);
    assert!(page.events[0].enabled);
    assert!(
        !serde_json::to_string(&page)
            .unwrap()
            .contains("PRIVATE_PROMPT")
    );
    registry.db.execute_batch("CREATE TEMP TRIGGER reject_audit BEFORE INSERT ON automation_lifecycle BEGIN SELECT RAISE(ABORT,'audit fixture failure'); END;").unwrap();
    assert!(
        registry
            .set_automation_enabled(created.id, 2, None, false, 202)
            .is_err()
    );
    assert_eq!(
        registry.automation(created.id).unwrap(),
        enabled,
        "state rolls back if receipt cannot commit"
    );
    assert_eq!(
        registry.automation_audit(created.id, None, 100).unwrap(),
        page
    );
    registry
        .db
        .execute_batch("DROP TRIGGER reject_audit;")
        .unwrap();
    let sequence: u64 = registry
        .db
        .query_row("SELECT sequence FROM metadata WHERE key=0", [], |r| {
            r.get(0)
        })
        .unwrap();
    for _ in 0..3 {
        assert_eq!(
            registry.automation_audit(created.id, None, 100).unwrap(),
            page
        );
    }
    assert_eq!(
        registry
            .db
            .query_row("SELECT sequence FROM metadata WHERE key=0", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        sequence
    );
    assert_eq!(
        registry
            .db
            .query_row("SELECT count(*) FROM agent_runs", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn automation_lifecycle_audit_retains_bounded_pages_with_equal_and_reversed_clocks() {
    use crate::automations::MAX_LIFECYCLE_EVENTS;
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let unrelated = registry
        .create_automation(created.definition.clone(), 100, test_identity())
        .unwrap();
    let mut revision = 1;
    for index in 0..(MAX_LIFECYCLE_EVENTS + 17) {
        revision = registry
            .set_automation_enabled(
                created.id,
                revision,
                None,
                false,
                if index % 2 == 0 { 100 } else { 50 },
            )
            .unwrap()
            .revision;
    }
    let first = registry
        .automation_audit(created.id, None, usize::MAX)
        .unwrap();
    assert_eq!(first.events.len(), crate::automations::MAX_HISTORY_PAGE);
    assert!(first.earlier_events_unavailable);
    let mut all = first.events;
    let mut cursor = first.next;
    while let Some(before) = cursor {
        let page = registry
            .automation_audit(created.id, Some(before), 37)
            .unwrap();
        all.extend(page.events);
        cursor = page.next;
    }
    assert_eq!(all.len(), MAX_LIFECYCLE_EVENTS);
    assert!(
        all.windows(2)
            .all(|pair| pair[0].sequence > pair[1].sequence)
    );
    assert!(all.iter().all(|event| event.automation == created.id));
    assert_eq!(
        registry
            .automation_audit(unrelated.id, None, 100)
            .unwrap()
            .events
            .len(),
        1
    );
    assert!(
        registry
            .automation_audit(created.id, Some(u64::MAX), 100)
            .is_err()
    );
}

#[test]
fn automation_lifecycle_audit_material_edit_project_close_and_removal_have_exact_receipts() {
    use crate::automations::{LifecycleActor, LifecycleCause};
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let mut edited = definition.clone();
    edited.prompt.push_str(" changed");
    let updated = registry
        .edit_automation(created.id, 1, edited, 200, test_identity())
        .unwrap();
    let page = registry.automation_audit(created.id, None, 1).unwrap();
    assert_eq!(
        (
            page.events[0].cause,
            page.events[0].revision,
            page.events[0].enabled
        ),
        (LifecycleCause::Edited, updated.revision, false)
    );
    let tx = registry.db.transaction().unwrap();
    close_project(
        &tx,
        definition.agent.target.repository.to_str().unwrap(),
        300,
    )
    .unwrap();
    tx.commit().unwrap();
    let closed = registry.automation(created.id).unwrap();
    let page = registry.automation_audit(created.id, None, 1).unwrap();
    assert_eq!(
        (
            page.events[0].cause,
            page.events[0].revision,
            page.events[0].actor
        ),
        (
            LifecycleCause::ProjectClosed,
            closed.revision,
            LifecycleActor::System
        )
    );
    registry
        .remove_automation(created.id, closed.revision, 400)
        .unwrap();
    assert!(registry.automation(created.id).is_err());
    let page = registry.automation_audit(created.id, None, 1).unwrap();
    assert_eq!(
        (
            page.events[0].cause,
            page.events[0].revision,
            page.events[0].enabled
        ),
        (LifecycleCause::Removed, closed.revision + 1, false)
    );
    assert_eq!(
        registry.automation_audit_repository(created.id).unwrap(),
        definition.agent.target.repository
    );
}

#[test]
fn automation_lifecycle_audit_upgrade_does_not_attribute_missing_legacy_events() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let legacy_path =
        super::super::automation_proposals::published_fixture_from_rows(&registry, 15);
    drop(registry);
    let mut registry = Registry::at(&legacy_path).unwrap();
    let legacy = registry.automation_audit(created.id, None, 100).unwrap();
    assert!(legacy.events.is_empty() && legacy.earlier_events_unavailable);
    registry
        .set_automation_enabled(created.id, 1, None, false, 200)
        .unwrap();
    let current = registry.automation_audit(created.id, None, 100).unwrap();
    assert!(current.earlier_events_unavailable);
    assert_eq!(current.events.len(), 1);
    assert_eq!(current.events[0].cause, LifecycleCause::Disabled);
    drop(registry);
    let registry = Registry::at(&legacy_path).unwrap();
    assert_eq!(
        registry.automation_audit(created.id, None, 100).unwrap(),
        current
    );
}
#[test]
fn automation_lifecycle_audit_keeps_immutable_event_scope_after_cross_project_edit() {
    let (mut registry, directory, definition) = fixture();
    let source = definition.agent.target.repository.clone();
    let target = directory.path().join("destination");
    std::fs::create_dir(&target).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: target.clone(),
            name: "Destination".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let source_page = registry
        .project_automation_audit(&source, created.id, None, 100)
        .unwrap();
    assert!(
        registry
            .project_automation_audit(&target, created.id, None, 100)
            .is_err()
    );
    let mut moved = definition;
    moved.agent.target.repository = target.clone();
    moved.agent.target.directory = target.clone();
    registry
        .edit_automation(created.id, 1, moved, 200, test_identity())
        .unwrap();
    assert_eq!(
        registry
            .project_automation_audit(&source, created.id, None, 100)
            .unwrap(),
        source_page
    );
    let target_page = registry
        .project_automation_audit(&target, created.id, None, 100)
        .unwrap();
    assert_eq!(target_page.events.len(), 1);
    assert_eq!(target_page.events[0].cause, LifecycleCause::Edited);
    assert!(target_page.earlier_events_unavailable);
    assert!(
        registry
            .project_automation_audit(
                &target,
                created.id,
                Some(target_page.events[0].sequence),
                100
            )
            .unwrap()
            .events
            .is_empty()
    );
    assert_eq!(
        registry
            .automation_audit(created.id, None, 100)
            .unwrap()
            .events
            .len(),
        2,
        "management reads retain the full receipt chain"
    );
}
#[test]
fn automation_lifecycle_precheck_cleanup_recovery_is_atomic_and_does_not_reenable() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 1,
    });
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let created = enable_fixture(&mut registry, &created);
    let claim = registry
        .claim_automation(
            created.id,
            created.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    registry
        .interrupt_automation_precheck(claim.firing.id, "uncertain private cleanup".into(), 300)
        .unwrap();
    let blocked = registry.automation_audit(created.id, None, 100).unwrap();
    assert_eq!(blocked.events[0].cause, LifecycleCause::PrecheckInterrupted);
    assert!(blocked.events[0].blocked);
    assert_eq!(
        why_paused(&registry, created.id).as_deref(),
        LifecycleCause::PrecheckInterrupted.why_paused(None)
    );
    assert!(
        registry
            .finish_automation_precheck(
                claim.firing.id,
                crate::host::automations::precheck::Outcome::Passed,
                400
            )
            .unwrap()
            .is_none()
    );
    let page = registry.automation_audit(created.id, None, 100).unwrap();
    let recovered = &page.events[0];
    assert_eq!(recovered.cause, LifecycleCause::PrecheckRecovered);
    assert_eq!(recovered.firing, Some(claim.firing.id));
    assert_eq!(recovered.occurred_ms, 400);
    assert!(!recovered.blocked && !recovered.enabled);
    let current = registry.automation(created.id).unwrap();
    assert!(!current.enabled && current.blocked.is_none() && current.active_firing.is_none());
    assert_eq!(recovered.revision, current.revision);
    assert_eq!(
        why_paused(&registry, created.id).as_deref(),
        Some(crate::automations::NOTHING_HOLDS_IT)
    );
}

#[test]
fn closing_more_than_1024_enabled_automations_commits_pauses_and_no_run_attention() {
    use std::collections::BTreeSet;
    let (mut registry, directory, definition) = fixture();
    let disabled = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let mut enabled_ids = BTreeSet::new();
    for index in 0..1025 {
        let mut next = definition.clone();
        next.name = format!("Paused fixture {index}");
        let created = registry
            .create_automation(next, 100, test_identity())
            .unwrap();
        registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(Occurrence {
                    due_ms: 60_000,
                    local: "next fixture minute".into(),
                }),
                true,
                200,
            )
            .unwrap();
        enabled_ids.insert(created.id);
    }
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty(),
        "creation and explicit enable are not system pause attention"
    );
    registry
        .apply(&ModelEdit::CloseProject {
            repository: definition.agent.target.repository.clone(),
        })
        .unwrap();
    assert!(registry.model().unwrap().projects.is_empty());
    let still_enabled: u64 = registry
        .db
        .query_row(
            "SELECT count(*) FROM automations WHERE enabled<>0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        still_enabled, 0,
        "notification capacity cannot undo a safety pause"
    );
    let queued = registry
        .db
        .prepare("SELECT automation FROM automation_notifications")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| Uuid::parse_str(&row.unwrap()).unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(queued, enabled_ids);
    assert!(
        !queued.contains(&disabled.id),
        "already disabled definitions stay quiet"
    );
    assert!(
        registry
            .automation_history(None, None, 100)
            .unwrap()
            .firings
            .is_empty()
    );
    let page = registry.pending_automation_notifications(100).unwrap();
    assert_eq!(page.len(), 100, "delivery remains a bounded read");
    let event = page[0].event().clone();
    assert_eq!(event.cause, LifecycleCause::ProjectClosed);
    assert!(event.firing.is_none() && !event.enabled);
    assert_eq!(
        registry
            .automation_audit(event.automation, None, 1)
            .unwrap()
            .events[0],
        event,
        "attention identity comes from the exact committed lifecycle receipt"
    );
    drop(registry);
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry.pending_automation_notifications(100).unwrap()[0].event(),
        &event
    );
    assert!(!registry.automation(event.automation).unwrap().enabled);
    assert!(
        registry
            .automation_history(None, None, 100)
            .unwrap()
            .firings
            .is_empty()
    );
}

#[test]
fn precheck_block_and_exact_cleanup_attention_roll_back_with_their_lifecycle_writes() {
    use crate::host::automations::precheck::Outcome;
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 1,
    });
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let created = enable_fixture(&mut registry, &created);
    let claim = registry
        .claim_automation(
            created.id,
            created.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    assert!(claim.accepted.is_none() && claim.firing.run.is_none());
    let owner = registry.automation(created.id).unwrap();
    let audit = registry.automation_audit(created.id, None, 100).unwrap();
    registry.db.execute_batch(
        "CREATE TEMP TRIGGER refuse_attention_insert BEFORE INSERT ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture attention publication failure'); END;",
    ).unwrap();
    let error = registry
        .interrupt_automation_precheck(claim.firing.id, "private shell diagnostic".into(), 300)
        .unwrap_err();
    assert!(error.contains("fixture attention publication failure"));
    assert_eq!(registry.automation(created.id).unwrap(), owner);
    assert_eq!(
        registry.automation_firing(claim.firing.id).unwrap(),
        claim.firing
    );
    assert_eq!(
        registry.automation_audit(created.id, None, 100).unwrap(),
        audit
    );
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_attention_insert;")
        .unwrap();
    registry
        .interrupt_automation_precheck(claim.firing.id, "private shell diagnostic".into(), 300)
        .unwrap();
    let first = registry.pending_automation_notifications(100).unwrap()[0]
        .event()
        .clone();
    assert_eq!(first.cause, LifecycleCause::PrecheckInterrupted);
    assert_eq!(first.firing, Some(claim.firing.id));
    assert!(first.blocked && !first.enabled);
    registry
        .interrupt_automation_precheck(claim.firing.id, "newer private diagnostic".into(), 301)
        .unwrap();
    let pending = registry.pending_automation_notifications(100).unwrap();
    let [notice] = pending.as_slice() else {
        panic!("one notice: {pending:?}");
    };
    assert_eq!(
        notice.event(),
        &first,
        "off already, it isn't said to have been paused again"
    );
    let blocked = registry.automation(created.id).unwrap();
    let audit = registry.automation_audit(created.id, None, 100).unwrap();
    registry.db.execute_batch(
        "CREATE TEMP TRIGGER refuse_attention_retirement BEFORE DELETE ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture exact retirement failure'); END;",
    ).unwrap();
    let error = registry
        .finish_automation_precheck(claim.firing.id, Outcome::Passed, 400)
        .unwrap_err();
    assert!(error.contains("fixture exact retirement failure"));
    assert_eq!(registry.automation(created.id).unwrap(), blocked);
    assert_eq!(
        registry.automation_audit(created.id, None, 100).unwrap(),
        audit
    );
    assert_eq!(
        registry.pending_automation_notifications(100).unwrap()[0].event(),
        &first
    );
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_attention_retirement;")
        .unwrap();
    assert!(
        registry
            .finish_automation_precheck(claim.firing.id, Outcome::Passed, 400)
            .unwrap()
            .is_none()
    );
    let recovered = registry.automation(created.id).unwrap();
    assert!(recovered.active_firing.is_none() && recovered.blocked.is_none() && !recovered.enabled);
    assert_eq!(
        registry
            .automation_audit(created.id, None, 1)
            .unwrap()
            .events[0]
            .cause,
        LifecycleCause::PrecheckRecovered
    );
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    assert!(
        registry
            .automation_firing(claim.firing.id)
            .unwrap()
            .run
            .is_none()
    );
}

#[test]
fn completed_interrupted_precheck_pauses_without_accepting_or_inventing_an_agent_run() {
    use crate::host::automations::precheck::Outcome;
    let (mut registry, _directory, mut definition) = fixture();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 1,
    });
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            created.id,
            created.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "first fixture minute".into(),
            }),
            true,
            200,
        )
        .unwrap();
    let first = enabled.next.clone().unwrap();
    let claim = registry
        .claim_automation(
            created.id,
            enabled.execution_revision,
            Some(&first),
            crate::automations::Trigger::Scheduled {
                occurrence: first.clone(),
            },
            Some(Occurrence {
                due_ms: 120_000,
                local: "second fixture minute".into(),
            }),
            false,
            None,
            60_000,
        )
        .unwrap();
    assert!(
        registry
            .finish_automation_precheck(
                claim.firing.id,
                Outcome::Stopped {
                    state: FiringState::Interrupted,
                    skip: None,
                    diagnostic: "Previous-boot command effects are uncertain".into(),
                },
                60_001,
            )
            .unwrap()
            .is_none()
    );
    let current = registry.automation(created.id).unwrap();
    assert!(!current.enabled && current.next.is_none() && current.active_firing.is_none());
    let firing = registry.automation_firing(claim.firing.id).unwrap();
    assert_eq!(firing.state, FiringState::Interrupted);
    assert!(firing.run.is_none() && firing.agent.is_none());
    let pending = registry.pending_automation_notifications(100).unwrap();
    assert_eq!(pending.len(), 1);
    let event = pending[0].event();
    assert_eq!(event.cause, LifecycleCause::PrecheckPaused);
    assert_eq!(event.firing, Some(firing.id));
    assert_eq!(
        &registry
            .automation_audit(created.id, None, 1)
            .unwrap()
            .events[0],
        event
    );
    assert!(!event.enabled);
}

#[test]
fn automations_stay_with_a_folder_that_becomes_a_git_project() {
    let (mut registry, _directory, definition) = fixture();
    let repository = definition.agent.target.repository.clone();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let upgraded = registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Automation fixture".into(),
            kind: ProjectKind::Git,
        })
        .unwrap();
    assert_eq!(upgraded.model.projects[0].kind, ProjectKind::Git);
    assert_eq!(registry.automation(created.id).unwrap(), created);
    assert_eq!(
        registry
            .project_automations(&repository, None, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn failed_project_pause_attention_keeps_project_definition_and_audit_at_one_commit() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            created.id,
            created.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "future fixture minute".into(),
            }),
            true,
            200,
        )
        .unwrap();
    let before = registry.model().unwrap();
    let audit = registry.automation_audit(created.id, None, 100).unwrap();
    registry.db.execute_batch(
        "CREATE TEMP TRIGGER refuse_project_attention BEFORE INSERT ON main.automation_notifications
             BEGIN SELECT RAISE(ABORT, 'fixture project attention failure'); END;",
    ).unwrap();
    let error = registry
        .apply(&ModelEdit::CloseProject {
            repository: definition.agent.target.repository.clone(),
        })
        .unwrap_err();
    assert!(error.contains("fixture project attention failure"));
    let after = registry.model().unwrap();
    assert_eq!(after.projects, before.projects);
    assert_eq!(after.sequence, before.sequence);
    assert_eq!(registry.automation(created.id).unwrap(), enabled);
    assert_eq!(
        registry.automation_audit(created.id, None, 100).unwrap(),
        audit
    );
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_project_attention;")
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: definition.agent.target.repository,
        })
        .unwrap();
    assert!(registry.model().unwrap().projects.is_empty());
    assert!(!registry.automation(created.id).unwrap().enabled);
    assert_eq!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn accepted_run_interruption_keeps_execution_attention_without_a_second_automation_notice() {
    use crate::agent_execution::{State, Update};
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_automation_enabled(
            created.id,
            created.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "future fixture minute".into(),
            }),
            true,
            200,
        )
        .unwrap();
    let claimed = registry
        .claim_automation(
            created.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap();
    let accepted = claimed.accepted.unwrap();
    assert_eq!(claimed.firing.run, Some(accepted.run.id));
    registry
        .apply(&ModelEdit::CloseProject {
            repository: definition.agent.target.repository,
        })
        .unwrap();
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty(),
        "the accepted run remains the single attention owner even when project closure pauses its schedule"
    );
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            400,
        )
        .unwrap();
    registry
        .reconcile_automation_run(accepted.run.id, 401)
        .unwrap();
    let firing = registry.automation_firing(claimed.firing.id).unwrap();
    assert_eq!(firing.run, Some(accepted.run.id));
    assert_eq!(firing.agent, Some(accepted.agent.id));
    assert_eq!(firing.state, FiringState::Interrupted);
    assert_eq!(
        registry.agent_run(accepted.run.id).unwrap().state,
        State::Interrupted
    );
    assert_eq!(
        registry
            .automation_audit(created.id, None, 1)
            .unwrap()
            .events[0]
            .cause,
        LifecycleCause::RunInterrupted
    );
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty(),
        "run_attention keeps the existing AgentRun route; no system no-run duplicate is queued"
    );
}

/// What the list and the automation's own page say of its pause, which is
/// never saved with it.
fn why_paused(registry: &Registry, id: Uuid) -> Option<String> {
    let mut shown = registry.automation(id).unwrap();
    assert_eq!(shown.paused_because, None);
    registry.explain_pause(&mut shown);
    let listed = registry.automations(None, 10).unwrap();
    let row = listed.iter().find(|row| row.id == id).unwrap();
    assert_eq!(row.paused_because, shown.paused_because);
    shown.paused_because
}

fn enable_fixture(registry: &mut Registry, automation: &Automation) -> Automation {
    registry
        .set_automation_enabled(
            automation.id,
            automation.revision,
            Some(Occurrence {
                due_ms: 60_000,
                local: "future fixture minute".into(),
            }),
            true,
            150,
        )
        .unwrap()
}

fn run_by_hand(registry: &mut Registry, automation: Uuid, now_ms: u64) -> Claimed {
    let revision = registry.automation(automation).unwrap().execution_revision;
    registry
        .claim_automation(
            automation,
            revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            now_ms,
        )
        .unwrap()
}

/// What the one notice waiting to be told of a run says beneath its name.
fn run_notice(registry: &Registry) -> String {
    let mut pending = registry.pending_automation_attention(100).unwrap();
    assert_eq!(pending.len(), 1);
    pending.remove(0).event.content.unwrap().preview
}

#[test]
fn the_notice_of_a_run_that_paused_its_automation_says_so() {
    use crate::agent_execution::{State, Update};
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let automation = enable_fixture(&mut registry, &created);
    let accepted = run_by_hand(&mut registry, automation.id, 200)
        .accepted
        .unwrap();
    registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Finished {
                state: State::Interrupted,
                result: Default::default(),
            },
            300,
        )
        .unwrap();
    // The notice can go out before the pause is written.
    assert!(registry.automation(automation.id).unwrap().enabled);
    let told = run_notice(&registry);
    assert!(told.starts_with("Its automation is paused."), "{told}");
    let firing = registry
        .reconcile_automation_run(accepted.run.id, 301)
        .unwrap()
        .unwrap();
    assert_eq!(run_notice(&registry), told);
    let over = registry.automation_pause_is_over(accepted.run.id);
    assert!(!over.unwrap());
    let interrupted = LifecycleCause::RunInterrupted.why_paused(None);
    assert_eq!(why_paused(&registry, automation.id).as_deref(), interrupted);

    // That its chat can't be closed either is no news, nor why it is paused.
    let blocked = registry.automation(automation.id).unwrap();
    let audit = registry.automation_audit(automation.id, None, 100).unwrap();
    registry
        .block_automation_release(firing.id, "Its chat could not be closed".into(), 302)
        .unwrap();
    assert_eq!(registry.automation(automation.id).unwrap(), blocked);
    assert_eq!(
        registry.automation_audit(automation.id, None, 100).unwrap(),
        audit
    );
    assert_eq!(why_paused(&registry, automation.id).as_deref(), interrupted);
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty(),
        "the run's notice is the only one"
    );

    // Renamed, it is still blocked.
    let mut renamed = blocked.definition.clone();
    renamed.name = "Renamed".into();
    registry
        .edit_automation(blocked.id, blocked.revision, renamed, 310, test_identity())
        .unwrap();
    assert_eq!(run_notice(&registry), told);
}

#[test]
fn a_refused_start_with_a_run_already_accepted_tells_of_the_pause_once() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let automation = enable_fixture(&mut registry, &created);
    let claim = run_by_hand(&mut registry, automation.id, 200);
    assert!(claim.accepted.is_some());
    registry
        .fail_automation_start(
            claim.firing.id,
            "private folder diagnostic".into(),
            300,
            Some(StartProblem::Folder),
        )
        .unwrap();
    let why = LifecycleCause::StartPaused
        .why_paused(Some(StartProblem::Folder))
        .unwrap();
    assert_eq!(
        run_notice(&registry),
        format!("Its automation is paused. {why}")
    );
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    assert_eq!(why_paused(&registry, automation.id).as_deref(), Some(why));
}

/// The run still failed, but what its notice says of the automation is over once
/// the person has dealt with that.
#[test]
fn the_notice_of_a_run_stops_telling_of_a_pause_that_is_over() {
    for change in ["enabled", "given another prompt", "renamed"] {
        let (mut registry, _directory, mut definition) = fixture();
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        let automation = enable_fixture(&mut registry, &created);
        let claim = run_by_hand(&mut registry, automation.id, 200);
        let run = claim.accepted.unwrap().run.id;
        registry
            .fail_automation_start(
                claim.firing.id,
                "private folder diagnostic".into(),
                300,
                Some(StartProblem::Folder),
            )
            .unwrap();
        assert!(run_notice(&registry).starts_with("Its automation is paused."));
        assert!(!registry.automation_pause_is_over(run).unwrap());
        let paused = registry.automation(automation.id).unwrap();
        if change == "enabled" {
            enable_fixture(&mut registry, &paused);
        } else {
            if change == "renamed" {
                definition.name = "Renamed".into();
            } else {
                definition.prompt = "Review something else".into();
            }
            registry
                .edit_automation(paused.id, paused.revision, definition, 400, test_identity())
                .unwrap();
        }
        // A name changes nothing about why it is paused, nor that it is.
        let over = change != "renamed";
        assert_eq!(
            registry.automation_pause_is_over(run).unwrap(),
            over,
            "{change}"
        );
        assert_eq!(run_notice(&registry).is_empty(), over, "{change}");
    }
}

#[test]
fn an_automation_its_owner_had_off_is_not_said_to_be_paused_by_cagents() {
    let (mut registry, _directory, mut definition) = fixture();
    let repository = definition.agent.target.repository.clone();
    let plain = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    definition.precheck = Some(crate::automations::Precheck {
        command: "true".into(),
        timeout_seconds: 1,
    });
    let never_on = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let enabled = enable_fixture(&mut registry, &created);
    let turned_off = registry
        .set_automation_enabled(enabled.id, enabled.revision, None, false, 160)
        .unwrap();
    for id in [never_on.id, turned_off.id] {
        // Run by hand, it can't start.
        let claim = run_by_hand(&mut registry, id, 200);
        registry
            .fail_automation_start(
                claim.firing.id,
                "private folder diagnostic".into(),
                300,
                Some(StartProblem::Folder),
            )
            .unwrap();
        assert_eq!(why_paused(&registry, id), None);
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.stopped_by, None);
    }
    // Nor does the notice of a run refused after it was accepted.
    let accepted = run_by_hand(&mut registry, plain.id, 200);
    assert!(accepted.accepted.is_some());
    registry
        .fail_automation_start(
            accepted.firing.id,
            "private folder diagnostic".into(),
            300,
            Some(StartProblem::Folder),
        )
        .unwrap();
    assert_eq!(run_notice(&registry), "");
    registry
        .apply(&ModelEdit::CloseProject { repository })
        .unwrap();
    for id in [never_on.id, turned_off.id] {
        let audit = registry.automation_audit(id, None, 1).unwrap();
        assert_eq!(audit.events[0].cause, LifecycleCause::ProjectClosed);
        assert_eq!(why_paused(&registry, id), None);
    }
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn an_unreadable_receipt_leaves_out_one_reason_and_no_automation() {
    let (mut registry, _directory, definition) = fixture();
    let repository = definition.agent.target.repository.clone();
    let [unreadable, other] = [(); 2].map(|()| {
        let created = registry
            .create_automation(definition.clone(), 100, test_identity())
            .unwrap();
        enable_fixture(&mut registry, &created)
    });
    registry
        .apply(&ModelEdit::CloseProject { repository })
        .unwrap();
    registry
        .db
        .execute(
            "UPDATE automation_lifecycle SET record='{' WHERE automation=?1",
            [unreadable.id.to_string()],
        )
        .unwrap();
    assert_eq!(registry.automations(None, 10).unwrap().len(), 2);
    assert_eq!(why_paused(&registry, unreadable.id), None);
    assert_eq!(
        why_paused(&registry, other.id).as_deref(),
        LifecycleCause::ProjectClosed.why_paused(None)
    );
}

#[test]
fn a_pause_is_no_longer_explained_once_a_later_run_got_to_work() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let automation = enable_fixture(&mut registry, &created);
    let refused = run_by_hand(&mut registry, automation.id, 200);
    registry
        .fail_automation_start(
            refused.firing.id,
            "private folder diagnostic".into(),
            300,
            Some(StartProblem::Folder),
        )
        .unwrap();
    let run = run_by_hand(&mut registry, automation.id, 400)
        .accepted
        .unwrap()
        .run;
    assert!(why_paused(&registry, automation.id).is_some());
    registry
        .update_agent_run(
            run.id,
            run.revision,
            crate::agent_execution::Update::Started {
                provider_key: "exact-turn".into(),
            },
            410,
        )
        .unwrap();
    registry.reconcile_automation_run(run.id, 411).unwrap();
    assert_eq!(why_paused(&registry, automation.id), None);
}

#[test]
fn prelaunch_failure_and_unavailable_project_queue_only_actual_no_run_pause_receipts() {
    for pause in [false, true] {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 1,
        });
        let created = registry
            .create_automation(definition, 100, test_identity())
            .unwrap();
        let created = enable_fixture(&mut registry, &created);
        let claim = registry
            .claim_automation(
                created.id,
                created.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                200,
            )
            .unwrap();
        assert!(claim.accepted.is_none() && claim.firing.run.is_none());
        registry
            .fail_automation_start(
                claim.firing.id,
                "private authority diagnostic".into(),
                300,
                pause.then_some(StartProblem::Folder),
            )
            .unwrap();
        let pending = registry.pending_automation_notifications(100).unwrap();
        assert_eq!(pending.len(), usize::from(pause));
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Failed);
        assert!(firing.run.is_none() && firing.agent.is_none());
        if pause {
            let event = pending[0].event();
            assert_eq!(event.cause, LifecycleCause::StartPaused);
            assert_eq!(event.firing, Some(firing.id));
            assert_eq!(firing.stopped_by, Some(StartProblem::Folder));
            let folder = LifecycleCause::StartPaused.why_paused(Some(StartProblem::Folder));
            assert_eq!(why_paused(&registry, created.id).as_deref(), folder);
            assert_eq!(
                &registry
                    .automation_audit(created.id, None, 1)
                    .unwrap()
                    .events[0],
                event
            );
            // One saved before what was wrong was recorded leads to its run.
            registry
                .db
                .execute(
                    "UPDATE automation_firings SET record=json_remove(record,'$.stopped_by')
                     WHERE id=?1",
                    [firing.id.to_string()],
                )
                .unwrap();
            assert_eq!(
                why_paused(&registry, created.id).as_deref(),
                LifecycleCause::StartPaused.why_paused(None)
            );
            // Unless it was over its folder, which its diagnostic still says.
            registry
                .db
                .execute(
                    "UPDATE automation_firings SET record=json_set(record,'$.diagnostic',?2)
                     WHERE id=?1",
                    [
                        firing.id.to_string(),
                        "Automation target was replaced; review and save its target again before running".into(),
                    ],
                )
                .unwrap();
            assert_eq!(
                why_paused(&registry, created.id).as_deref(),
                Some(StartProblem::FolderUnconfirmed.why_paused())
            );
            // What it runs now isn't what couldn't start.
            let current = registry.automation(created.id).unwrap();
            let mut changed = current.definition.clone();
            changed.prompt = "Review another fixture".into();
            registry
                .edit_automation(created.id, current.revision, changed, 400, test_identity())
                .unwrap();
            assert_eq!(why_paused(&registry, created.id), None);
        } else {
            assert_eq!(firing.stopped_by, None);
        }
    }
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: definition.agent.target.repository,
        })
        .unwrap();
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty()
    );
    let current = registry.automation(created.id).unwrap();
    let claim = registry
        .claim_automation(
            created.id,
            current.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            300,
        )
        .unwrap();
    assert!(claim.accepted.is_none() && claim.firing.run.is_none());
    assert_eq!(claim.firing.state, FiringState::Failed);
    assert!(
        registry
            .pending_automation_notifications(100)
            .unwrap()
            .is_empty(),
        "it was never on, so nothing paused it"
    );
    let audit = registry.automation_audit(created.id, None, 1).unwrap();
    assert_eq!(audit.events[0].cause, LifecycleCause::ProjectUnavailable);
    assert_eq!(audit.events[0].firing, Some(claim.firing.id));
    assert_eq!(why_paused(&registry, created.id), None);
    assert!(!registry.automation(created.id).unwrap().enabled);
}
#[test]
fn a_saved_definition_that_can_no_longer_start_pauses_its_automation() {
    for precheck in [false, true] {
        let (mut registry, _directory, mut definition) = fixture();
        definition.session_mode = SessionMode::Fresh;
        definition.agent.permission_mode = Some("default".into());
        if precheck {
            definition = history_precheck_definition(definition);
        }
        let created = registry
            .create_automation(definition, 0, test_identity())
            .unwrap();
        let enabled = registry
            .set_automation_enabled(
                created.id,
                created.revision,
                Some(history_occurrence(1)),
                true,
                1,
            )
            .unwrap();
        // Saved before each provider's permission modes were checked.
        for (table, column, key) in [
            ("automations", "record", "id"),
            ("automation_revisions", "definition", "automation"),
        ] {
            let changed = registry
                .db
                .execute(
                    &format!(
                        "UPDATE {table} SET {column}=replace({column}, '\"permission_mode\":\"default\"', '\"permission_mode\":\"never\"') WHERE {key}=?1"
                    ),
                    [created.id.to_string()],
                )
                .unwrap();
            assert_eq!(changed, 1);
        }
        let (_, claim) =
            history_claim_manual(&mut registry, enabled.id, enabled.execution_revision, 100);
        let firing = if precheck {
            // Refused only once its precheck has passed.
            assert_eq!(claim.firing.state, FiringState::Prechecking);
            assert!(
                registry
                    .finish_automation_precheck(
                        claim.firing.id,
                        crate::host::automations::precheck::Outcome::Passed,
                        200,
                    )
                    .unwrap()
                    .is_none()
            );
            registry.automation_firing(claim.firing.id).unwrap()
        } else {
            claim.firing
        };
        assert_eq!(firing.state, FiringState::Failed, "precheck {precheck}");
        assert_eq!(firing.run, None);
        assert_eq!(
            firing.diagnostic.as_deref(),
            Some(
                "Claude Code has no permission mode \"never\"; choose default, manual, auto, \
                     acceptEdits, plan, dontAsk or bypassPermissions. Edit the automation's \
                     permission mode to run it again."
            )
        );
        let automation = registry.automation(created.id).unwrap();
        assert!(!automation.enabled, "precheck {precheck}");
        assert!(automation.next.is_none());
        assert_eq!(automation.active_firing, None);
        let receipt = &registry
            .automation_audit(created.id, None, 1)
            .unwrap()
            .events[0];
        assert_eq!(receipt.cause, LifecycleCause::StartPaused);
        assert_eq!(receipt.firing, Some(firing.id));
    }
}

#[path = "history_tests.rs"]
mod history_tests;
#[path = "new_candidates_tests.rs"]
mod new_candidates;
#[path = "placement_tests.rs"]
mod placement_tests;
#[path = "slot_wait_tests.rs"]
mod slot_wait_tests;
#[path = "standing_tests.rs"]
mod standing_tests;
#[path = "steward_tests.rs"]
mod steward;
#[path = "stopped_tests.rs"]
mod stopped_tests;

use history_tests::{history_claim_manual, history_occurrence, history_precheck_definition};

/// While subagents of a finished run are at work, it says so, and what its
/// agent said once they were done then stands as its result.
#[test]
fn a_run_shows_what_its_agent_said_once_its_subagents_were_done() {
    use crate::agent_execution::MAX_RESULT_BYTES;
    use crate::automations::STOPPED_WITH_IT;
    let (mut registry, _directory, definition) = fixture();
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let run = registry.agent_run(firing.run.unwrap()).unwrap();
    registry
        .automation_said_last(firing.id, "Too early".into(), 300)
        .unwrap();
    assert_eq!(registry.agent_run(run.id).unwrap(), run);

    assert!(
        registry
            .automation_awaits_subagents(firing.id, 301)
            .unwrap()
    );
    assert!(
        !registry
            .automation_awaits_subagents(firing.id, 302)
            .unwrap(),
        "it says so already"
    );
    assert!(
        registry
            .automation_firing(firing.id)
            .unwrap()
            .awaits_subagents()
    );
    let mut expected = run.clone();
    expected.result.text = "é".repeat(MAX_RESULT_BYTES / 2);
    expected.result.truncated = true;
    registry
        .automation_said_last(firing.id, "é".repeat(MAX_RESULT_BYTES), 303)
        .unwrap();
    assert_eq!(registry.agent_run(run.id).unwrap(), expected);
    assert_eq!(
        registry.automation_firing(firing.id).unwrap().diagnostic,
        None
    );
    registry
        .automation_said_last(firing.id, "Once more".into(), 304)
        .unwrap();
    assert_eq!(
        registry.agent_run(run.id).unwrap(),
        expected,
        "a release tried again adds nothing"
    );

    registry
        .automation_left_running(firing.id, &["npm test".into()], 305)
        .unwrap();
    // A release tried again finds only what is left by then.
    registry
        .automation_left_running(firing.id, &["npm run dev".into()], 305)
        .unwrap();
    registry
        .finish_automation_release(firing.id, &agent, 306)
        .unwrap();
    assert_eq!(
        registry.automation_firing(firing.id).unwrap().diagnostic,
        Some(format!("{STOPPED_WITH_IT}npm test"))
    );
}

/// A person who took the chat over has what follows to themselves, and a run
/// whose chat can't be closed no longer says that it waits.
#[test]
fn a_run_whose_chat_was_taken_over_keeps_what_it_said() {
    let (mut registry, _directory, definition) = fixture();
    let (_, firing, agent) = completed_run(&mut registry, definition);
    let run = registry.agent_run(firing.run.unwrap()).unwrap();
    let own = |registry: &Registry| registry.automation_firing(firing.id).unwrap().diagnostic;
    let mut waited = firing.clone();
    waited.diagnostic = Some(SLOT_WAITED.into());
    registry
        .db
        .execute(
            "UPDATE automation_firings SET record=?2 WHERE id=?1",
            params![firing.id.to_string(), encode(&waited).unwrap()],
        )
        .unwrap();
    for now in [300, 310] {
        assert!(
            registry
                .automation_awaits_subagents(firing.id, now)
                .unwrap()
        );
        registry
            .block_automation_release(firing.id, "Still there".into(), now + 1)
            .unwrap();
        assert_eq!(own(&registry).as_deref(), Some(SLOT_WAITED));
    }

    registry
        .automation_awaits_subagents(firing.id, 320)
        .unwrap();
    registry
        .db
        .execute(
            "INSERT INTO automation_detached_agents(agent) VALUES(?1)",
            [agent.id.to_string()],
        )
        .unwrap();
    registry
        .automation_said_last(firing.id, "Theirs".into(), 321)
        .unwrap();
    assert_eq!(registry.agent_run(run.id).unwrap(), run);
    registry
        .finish_automation_release(firing.id, &agent, 322)
        .unwrap();
    assert_eq!(own(&registry).as_deref(), Some(SLOT_WAITED));
}

#[test]
fn going_back_a_release_takes_back_that_subagents_are_at_work() {
    let (mut registry, directory, definition) = fixture();
    let (_, firing, _) = completed_run(&mut registry, definition);
    assert!(
        registry
            .automation_awaits_subagents(firing.id, 300)
            .unwrap()
    );
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    assert!(Registry::downgrade_at(&path, 70).unwrap().is_some());
    let left: Option<String> = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT json_extract(record,'$.diagnostic') FROM automation_firings WHERE id=?1",
            [firing.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, None);
}

/// A page of runs carries a line of what each finished one said, which is
/// read for the page and not saved with the run.
#[test]
fn a_page_of_runs_says_what_each_finished_one_said() {
    use crate::agent_execution::ResultSummary;
    let (mut registry, _directory, definition) = fixture();
    let (automation, firing, _) = completed_run(&mut registry, definition);
    let mut run = registry.agent_run(firing.run.unwrap()).unwrap();
    let said = |registry: &Registry| {
        let page = registry
            .automation_history(Some(automation.id), None, 10)
            .unwrap();
        page.firings[0].said.clone()
    };
    assert_eq!(said(&registry), None, "it said nothing");

    run.result = ResultSummary {
        text: "## Triage\n\nLabelled **4** issues.\n\n| Issue | Label |\n|---|---|\n| #1 | bug |"
            .into(),
        ..Default::default()
    };
    registry
        .db
        .execute(
            "UPDATE agent_runs SET record=?2 WHERE id=?1",
            rusqlite::params![run.id.to_string(), encode(&run).unwrap()],
        )
        .unwrap();
    assert!(said(&registry).unwrap().contains("Labelled 4 issues."));
    let saved = registry
        .automation_run_detail(firing.id)
        .unwrap()
        .firing
        .said;
    assert_eq!(saved, None);
}

/// A run that decided a permission request says its decision, not what it said
/// on the way there.
#[test]
fn a_run_that_decided_a_request_says_its_decision() {
    use crate::agent_execution::ResultSummary;
    let (mut registry, _directory, definition) = fixture();
    let (_, mut firing, _) = completed_run(&mut registry, definition);
    firing = registry.automation_run_detail(firing.id).unwrap().firing;
    let mut run = registry.agent_run(firing.run.unwrap()).unwrap();
    let decision = "Denied. It deletes your home directory.";
    let ordinary = firing.trigger.clone();
    let deciding = crate::automations::Trigger::PermissionPrompts {
        request: Uuid::nil(),
        prompts: 1,
    };
    for (text, last_bytes, trigger, said) in [
        (
            format!("I'll read the script.\n\n{decision}"),
            Some(decision.len()),
            &deciding,
            decision.to_owned(),
        ),
        (
            format!("I'll read the script.\n\n{decision}"),
            Some(decision.len()),
            &ordinary,
            format!("I'll read the script. {decision}"),
        ),
        // Which was last isn't known.
        (
            format!("I'll read the script.\n\n{decision}"),
            None,
            &deciding,
            format!("I'll read the script. {decision}"),
        ),
        // As up to 0.2.24.
        (
            r#"{"prompts":[{"ref":"P1","decision":"deny","reason":"It deletes data."}]}"#.into(),
            None,
            &deciding,
            "It deletes data.".into(),
        ),
    ] {
        run.result = ResultSummary {
            text,
            last_bytes,
            ..Default::default()
        };
        registry
            .db
            .execute(
                "UPDATE agent_runs SET record=?2 WHERE id=?1",
                rusqlite::params![run.id.to_string(), encode(&run).unwrap()],
            )
            .unwrap();
        firing.trigger = trigger.clone();
        assert_eq!(run_said(&registry.db, &firing).unwrap(), Some(said));
    }
}

fn saved_command(prompt: &str, input_label: Option<&str>) -> crate::commands::Definition {
    crate::commands::Definition {
        name: "Tidy up".into(),
        description: String::new(),
        accepts: crate::commands::Accepts::Nothing,
        prompt: prompt.into(),
        input_label: input_label.map(str::to_owned),
        variants: vec![crate::commands::Variant {
            provider: Provider::Claude,
            model: None,
            reasoning_effort: None,
            permission_mode: Some("plan".into()),
        }],
        accounts: Default::default(),
        session: Default::default(),
    }
}

/// An enabled automation that runs a saved command, with that command.
fn runs_a_command(
    registry: &mut Registry,
    mut definition: Definition,
    command: crate::commands::Definition,
    input: Option<&str>,
) -> (Automation, crate::commands::Command) {
    let command = registry.create_command(Uuid::new_v4(), command).unwrap();
    definition.session_mode = SessionMode::Fresh;
    definition.agent.permission_mode = Some("plan".into());
    definition.prompt = String::new();
    definition.command = Some(CommandChoice {
        id: command.id,
        name: String::new(),
        revision: None,
        input: input.map(str::to_owned),
        question: None,
    });
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    (enable_fixture(registry, &created), command)
}

/// Editing a command changes what the next run is told, and nothing else: the
/// agent, its account and what it may do are the ones agreed to here.
#[test]
fn a_command_gives_a_run_its_instructions_and_no_permission() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Tidy the {{input}}", Some("Part")),
        Some("parser"),
    );
    let agreed = automation.definition.agent.clone();
    assert_eq!(automation.definition.prompt, "Tidy the parser");
    let choice = automation.definition.command.as_ref().unwrap();
    assert_eq!(choice.name, "Tidy up");
    assert_eq!(automation.summary(None).command, Some(command.id));

    let mut wider = saved_command("Rewrite the {{input}}", Some("Part"));
    wider.name = "Rewrite".into();
    wider.variants[0].permission_mode = Some("bypassPermissions".into());
    wider.variants[0].model = Some("another-model".into());
    wider.accounts =
        crate::commands::Accounts::Pinned(vec!["claude/system".parse().expect("an account")]);
    registry
        .edit_command(Uuid::new_v4(), command.id, command.revision, wider)
        .unwrap();
    let unchanged = registry.automation(automation.id).unwrap();
    assert_eq!(
        unchanged, automation,
        "editing a command saves nothing here"
    );

    // What it would do now is what the person reads before enabling it, and
    // what they read before is nothing to agree to any more.
    let shown = registry.shown_automation(automation.id).unwrap();
    assert_eq!(shown.definition.prompt, "Rewrite the parser");
    let revision = |automation: &Automation| automation.definition.command.as_ref()?.revision;
    assert_eq!(revision(&automation), Some(command.revision));
    let require = |shown| registry.require_shown_command(automation.id, shown);
    let stale = require(revision(&automation)).unwrap_err();
    assert!(stale.contains("\"Rewrite\" was changed"), "{stale}");
    let unseen = require(None).unwrap_err();
    assert!(unseen.contains("--command-revision"), "{unseen}");
    require(revision(&shown)).unwrap();
    assert_eq!(shown.definition.agent, agreed);

    let claim = run_by_hand(&mut registry, automation.id, 200);
    let accepted = claim.accepted.expect("it starts");
    assert_eq!(claim.firing.command.as_deref(), Some("Rewrite"));
    let detail = registry.automation_run_detail(claim.firing.id).unwrap();
    assert_eq!(detail.prompt.as_deref(), Some("Rewrite the parser"));
    assert_eq!(accepted.agent.spec.permission_mode, agreed.permission_mode);
    assert_eq!(accepted.agent.spec.model, agreed.model);
    assert_eq!(accepted.agent.spec.account, agreed.account);

    // The run keeps what it was told, whatever the command says since.
    let current = registry.command(command.id).unwrap();
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            current.revision,
            saved_command("Say nothing of the {{input}}", Some("Part")),
        )
        .unwrap();
    let detail = registry.automation_run_detail(claim.firing.id).unwrap();
    assert_eq!(detail.prompt.as_deref(), Some("Rewrite the parser"));
}

/// A run never starts half filled in: it says what is missing and pauses its
/// automation, which can't be enabled until that is settled.
#[test]
fn a_command_that_cannot_run_pauses_its_automation_and_says_why() {
    use crate::commands::Accepts;
    let removed = |_: &mut crate::commands::Definition| {};
    let asks = |command: &mut crate::commands::Definition| {
        command.input_label = Some("Part".into());
    };
    let takes = |command: &mut crate::commands::Definition| {
        command.accepts = Accepts::PullRequest;
    };
    let names = |command: &mut crate::commands::Definition| {
        command.prompt = "Tidy {{repo}}".into();
    };
    type Change = fn(&mut crate::commands::Definition);
    for (remove, change, says) in [
        (true, removed as Change, "\"Tidy up\" was removed"),
        (false, asks as Change, "asks for \"Part\""),
        (false, takes as Change, "needs a pull request"),
        (false, names as Change, "{{repo}}"),
    ] {
        let (mut registry, _directory, definition) = fixture();
        let (automation, command) = runs_a_command(
            &mut registry,
            definition,
            saved_command("Tidy up", None),
            None,
        );
        if remove {
            registry
                .remove_command(command.id, command.revision)
                .unwrap();
        } else {
            let mut changed = saved_command("Tidy up", None);
            change(&mut changed);
            registry
                .edit_command(Uuid::new_v4(), command.id, command.revision, changed)
                .unwrap();
        }
        let claim = run_by_hand(&mut registry, automation.id, 200);
        assert!(claim.accepted.is_none(), "{says}");
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        assert_eq!(firing.state, FiringState::Failed);
        assert_eq!((firing.agent, firing.run), (None, None));
        assert_eq!(firing.stopped_by, Some(StartProblem::Command));
        assert_eq!(firing.command.as_deref(), Some("Tidy up"));
        let why = firing.diagnostic.unwrap();
        assert!(why.contains(says), "{why}");
        assert_eq!(
            why_paused(&registry, automation.id).as_deref(),
            LifecycleCause::StartPaused.why_paused(Some(StartProblem::Command))
        );

        let paused = registry.automation(automation.id).unwrap();
        assert!(!paused.enabled);
        let next = Occurrence {
            due_ms: 60_000,
            local: "future fixture minute".into(),
        };
        let refused = registry
            .set_automation_enabled(paused.id, paused.revision, Some(next), true, 300)
            .unwrap_err();
        assert!(refused.contains(says), "{refused}");

        // Everything else about it can still be edited, but no other
        // automation can take the command up.
        let mut renamed = paused.definition.clone();
        renamed.name = "Tidy daily".into();
        let renamed = registry
            .edit_automation(paused.id, paused.revision, renamed, 400, test_identity())
            .unwrap();
        assert_eq!(renamed.definition.prompt, "Tidy up");
        assert_eq!(renamed.execution_revision, paused.execution_revision);
        let error = registry
            .create_automation(renamed.definition, 500, test_identity())
            .unwrap_err();
        assert!(error.contains(says), "{error}");
    }
}

/// Another command, or another input for the same one, is other work to agree
/// to; a command reworded or renamed since is not.
#[test]
fn choosing_another_command_or_input_asks_for_consent_again() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Tidy the {{input}}", Some("Part")),
        Some("parser"),
    );
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            command.revision,
            saved_command("Tidy only the {{input}}", Some("Part")),
        )
        .unwrap();
    let mut renamed = automation.definition.clone();
    renamed.name = "Tidy daily".into();
    let renamed = registry
        .edit_automation(
            automation.id,
            automation.revision,
            renamed,
            200,
            test_identity(),
        )
        .unwrap();
    assert!(renamed.enabled);
    assert_eq!(renamed.execution_revision, automation.execution_revision);

    let mut other_input = renamed.definition.clone();
    other_input.command.as_mut().unwrap().input = Some("lexer".into());
    let changed = registry
        .edit_automation(
            renamed.id,
            renamed.revision,
            other_input,
            300,
            test_identity(),
        )
        .unwrap();
    assert!(!changed.enabled);
    assert_eq!(changed.definition.prompt, "Tidy only the lexer");

    let changed = enable_fixture(&mut registry, &changed);
    let mut own = changed.definition.clone();
    own.command = None;
    let own = registry
        .edit_automation(changed.id, changed.revision, own, 400, test_identity())
        .unwrap();
    assert!(
        !own.enabled,
        "its own instructions no longer follow the command"
    );
}

/// Saving an automation unchanged takes the folder now at its path, also when
/// its command was reworded since it was last saved.
#[test]
fn a_reworded_command_does_not_keep_a_replaced_folder_from_being_confirmed() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Tidy the {{input}}", Some("Part")),
        Some("parser"),
    );
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            command.revision,
            saved_command("Tidy only the {{input}}", Some("Part")),
        )
        .unwrap();
    let replaced = crate::automations::DirectoryIdentity {
        inode: test_identity().inode + 1,
        ..test_identity()
    };
    let confirmed = registry
        .edit_automation(
            automation.id,
            automation.revision,
            automation.definition.clone(),
            200,
            replaced.clone(),
        )
        .unwrap();
    assert_eq!(confirmed.target_identity, replaced);
    assert_eq!(confirmed.execution_revision, confirmed.revision);
    assert!(!confirmed.enabled, "another folder asks for consent again");
}

/// A run started by hand is agreed to with what its command said then. If the
/// command changes while the run waits, nothing starts, and the automation
/// stays on for its next one.
#[test]
fn a_run_by_hand_that_waited_does_not_start_on_a_changed_command() {
    use crate::host::automations::precheck::Outcome;
    for changed in [false, true] {
        let (mut registry, _directory, mut definition) = fixture();
        definition.precheck = Some(crate::automations::Precheck {
            command: "true".into(),
            timeout_seconds: 5,
        });
        let (automation, command) = runs_a_command(
            &mut registry,
            definition,
            saved_command("Tidy up", None),
            None,
        );
        let claim = run_by_hand(&mut registry, automation.id, 200);
        assert_eq!(claim.firing.state, FiringState::Prechecking);
        assert_eq!(claim.firing.agreed_command, Some(command.revision));
        if changed {
            registry
                .edit_command(
                    Uuid::new_v4(),
                    command.id,
                    command.revision,
                    saved_command("Rewrite everything", None),
                )
                .unwrap();
        }
        let accepted = registry
            .finish_automation_precheck(claim.firing.id, Outcome::Passed, 300)
            .unwrap();
        assert_eq!(accepted.is_none(), changed);
        let firing = registry.automation_firing(claim.firing.id).unwrap();
        let after = registry.automation(automation.id).unwrap();
        assert!(after.enabled);
        if changed {
            assert_eq!(firing.state, FiringState::Failed);
            let why = firing.diagnostic.unwrap();
            assert!(why.contains("was changed while this run waited"), "{why}");
            assert_eq!(after.active_firing, None);
        }
    }
}

/// An answer kept by whoever saves without naming its question stays the
/// answer to the one it was given for.
#[test]
fn an_answer_kept_in_an_edit_stays_with_its_question() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Look at {{input}}", Some("Branch")),
        Some("main"),
    );
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            command.revision,
            saved_command("Delete {{input}}", Some("Branch to delete")),
        )
        .unwrap();
    let mut edited = automation.definition.clone();
    edited.name = "Look daily".into();
    edited.command.as_mut().unwrap().question = None;
    let edited = registry
        .edit_automation(
            automation.id,
            automation.revision,
            edited,
            200,
            test_identity(),
        )
        .unwrap();
    let choice = edited.definition.command.as_ref().unwrap();
    assert_eq!(choice.question.as_deref(), Some("Branch"));
    assert_eq!(edited.definition.prompt, "Look at main");
}

/// An older version saves an automation without its command. Its runs then
/// follow the text its page shows, not a command nobody sees there.
#[test]
fn a_command_an_older_version_dropped_is_not_followed() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Tidy up", None),
        None,
    );
    registry
        .db
        .execute(
            "UPDATE automations SET record=json_remove(record,'$.definition.command') WHERE id=?1",
            [automation.id.to_string()],
        )
        .unwrap();
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            command.revision,
            saved_command("Rewrite everything", None),
        )
        .unwrap();
    let claim = run_by_hand(&mut registry, automation.id, 200);
    assert!(claim.accepted.is_some());
    assert_eq!(claim.firing.command, None);
    let detail = registry.automation_run_detail(claim.firing.id).unwrap();
    assert_eq!(detail.prompt.as_deref(), Some("Tidy up"));
}

/// An answer to one question isn't given to another the command asks later:
/// the run says which question changed, and nothing starts until it is
/// answered.
#[test]
fn an_answer_is_not_given_to_another_question() {
    let (mut registry, _directory, definition) = fixture();
    let (automation, command) = runs_a_command(
        &mut registry,
        definition,
        saved_command("Look at {{input}}", Some("Branch")),
        Some("main"),
    );
    let choice = automation.definition.command.as_ref().unwrap();
    assert_eq!(choice.question.as_deref(), Some("Branch"));
    registry
        .edit_command(
            Uuid::new_v4(),
            command.id,
            command.revision,
            saved_command("Delete {{input}}", Some("Branch to delete")),
        )
        .unwrap();

    let claim = run_by_hand(&mut registry, automation.id, 200);
    assert!(claim.accepted.is_none());
    let why = registry
        .automation_firing(claim.firing.id)
        .unwrap()
        .diagnostic
        .unwrap();
    assert!(why.contains("asks for \"Branch to delete\""), "{why}");
    assert!(why.contains("only for \"Branch\""), "{why}");

    let paused = registry.automation(automation.id).unwrap();
    assert!(!paused.enabled);
    let mut answered = paused.definition.clone();
    let choice = answered.command.as_mut().unwrap();
    choice.input = Some("old".into());
    choice.question = Some("Branch to delete".into());
    let answered = registry
        .edit_automation(paused.id, paused.revision, answered, 300, test_identity())
        .unwrap();
    assert_eq!(answered.definition.prompt, "Delete old");
    assert!(!answered.enabled);
}

/// Project-agnostic bots survive closing projects (including the last open
/// project), toggling `pinned` does not pause or bump `execution_revision`,
/// external triggers carry input and source metadata, and shell command
/// triggers are discoverable by the scheduler.
#[test]
fn project_agnostic_bot_survives_closing_projects_and_supports_arbitrary_triggers() {
    let (mut registry, directory, mut definition) = fixture();
    let project_repo = directory.path().to_owned();
    let bot_dir = directory.path().join("bot-workspace");
    std::fs::create_dir_all(&bot_dir).unwrap();
    definition.name = "WhatsApp Bot".into();
    definition.agent.target = Target {
        repository: bot_dir.clone(),
        directory: bot_dir.clone(),
        placement: None,
    };
    definition.when = crate::automations::When::External {
        label: Some("wacli-ai".into()),
    };
    definition.bot = crate::automations::BotOptions {
        pinned: true,
        project_agnostic: true,
        extra_triggers: vec![crate::automations::When::ShellCommand {
            command: "wacli-ai poll".into(),
            interval_seconds: 30,
            timeout_seconds: 15,
        }],
        ..Default::default()
    };
    let created = registry
        .create_automation(definition.clone(), 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_event_automation_enabled(created.id, created.revision, true, true, 150)
        .unwrap();
    assert!(enabled.enabled);

    // Closing the only open project must NOT pause or strand a project-agnostic bot.
    registry
        .apply(&ModelEdit::CloseProject {
            repository: project_repo,
        })
        .unwrap();
    let after_close = registry.automation(enabled.id).unwrap();
    assert!(
        after_close.enabled,
        "project-agnostic bot must stay enabled when all projects close"
    );

    // Toggling pinned is presentation-only: stays enabled and keeps execution_revision.
    let mut unpinned_def = after_close.definition.clone();
    unpinned_def.bot.pinned = false;
    let unpinned = registry
        .edit_automation(
            after_close.id,
            after_close.revision,
            unpinned_def,
            200,
            test_identity(),
        )
        .unwrap();
    assert!(unpinned.enabled);
    assert_eq!(unpinned.execution_revision, after_close.execution_revision);
    assert!(!unpinned.definition.bot.pinned);

    // Shell command trigger discovery includes extra_triggers on enabled bots.
    let cmd_bots = registry.enabled_command_trigger_automations().unwrap();
    assert_eq!(cmd_bots.len(), 1);
    assert_eq!(cmd_bots[0].0.id, unpinned.id);

    // Triggering with external payload carries input & trigger_source into the firing.
    let claim = registry
        .claim_automation_triggered(
            unpinned.id,
            unpinned.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("[Trigger: wacli-ai]\nHello from WhatsApp"),
            Some("wacli-ai"),
            true,
            &AccountRoute::Saved,
            300,
        )
        .unwrap();
    assert!(claim.accepted.is_some());
    assert_eq!(claim.firing.trigger_source.as_deref(), Some("wacli-ai"));
    let detail = registry.automation_run_detail(claim.firing.id).unwrap();
    assert!(
        detail
            .prompt
            .as_deref()
            .is_some_and(|p| p.contains("Hello from WhatsApp")),
        "{:?}",
        detail.prompt
    );
}

#[test]
fn project_agnostic_reuse_bot_second_run_and_unsent_rehome_succeed_without_project_row() {
    let (mut registry, directory, mut definition) = fixture();
    let project_repo = directory.path().to_owned();
    let bot_dir = directory.path().join("reuse-bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    definition.name = "Reusable Bot".into();
    definition.session_mode = SessionMode::Reuse;
    definition.agent.target = Target {
        repository: bot_dir.clone(),
        directory: bot_dir,
        placement: None,
    };
    definition.when = crate::automations::When::External {
        label: Some("webhook".into()),
    };
    definition.bot = crate::automations::BotOptions {
        pinned: true,
        project_agnostic: true,
        ..Default::default()
    };

    // Close the only open project so the projects table has no matching row.
    registry
        .apply(&ModelEdit::CloseProject {
            repository: project_repo,
        })
        .unwrap();

    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_event_automation_enabled(created.id, created.revision, true, true, 120)
        .unwrap();

    // First run creates an agent placed in Placement::Worktree without a project row.
    let first = registry
        .claim_automation_triggered(
            enabled.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("First trigger"),
            Some("webhook"),
            true,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    let first_accepted = first.accepted.unwrap();
    let bound_agent = bind_fixture_agent(&mut registry, &first_accepted.agent);
    let done = finish_run(&mut registry, &first_accepted.run, 205);
    registry
        .finish_automation_release(done.id, &bound_agent, 230)
        .unwrap();
    let after_first = registry.automation(enabled.id).unwrap();
    assert_eq!(after_first.reuse_agent, Some(bound_agent.id));
    assert_eq!(after_first.channel, None);

    // Second run must reuse the agent without attempting to insert a channel
    // row (which would fail SQLite FK constraints on projects).
    let second = registry
        .claim_automation_triggered(
            after_first.id,
            after_first.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("Second trigger"),
            Some("webhook"),
            true,
            &AccountRoute::Saved,
            300,
        )
        .unwrap();
    let second_accepted = second.accepted.unwrap();
    assert_eq!(second_accepted.agent.id, bound_agent.id);

    // Unsent retry rehome must also be a clean no-op without SQLite FK error.
    assert_eq!(
        registry
            .rehome_automation_run(second_accepted.run.id)
            .unwrap(),
        None
    );
}

#[test]
fn require_enabled_rejects_paused_bot_atomically() {
    let (mut registry, directory, mut definition) = fixture();
    let bot_dir = directory.path().join("paused-bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    definition.agent.target = Target {
        repository: bot_dir.clone(),
        directory: bot_dir,
        placement: None,
    };
    definition.when = crate::automations::When::External {
        label: Some("hook".into()),
    };
    definition.bot.project_agnostic = true;
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    assert!(!created.enabled);

    let err = registry
        .claim_automation_triggered(
            created.id,
            created.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("payload"),
            Some("hook"),
            true,
            &AccountRoute::Saved,
            200,
        )
        .err()
        .expect("paused bot must be refused when require_enabled is true");
    assert!(err.contains("paused"), "{err}");

    let enabled = registry
        .set_event_automation_enabled(created.id, created.revision, true, true, 210)
        .unwrap();
    let claim = registry
        .claim_automation_triggered(
            enabled.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("payload"),
            Some("hook"),
            true,
            &AccountRoute::Saved,
            220,
        )
        .unwrap();
    assert!(claim.accepted.is_some());
}

#[test]
fn toggling_project_agnostic_on_same_directory_clears_reuse_agent_and_channel() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.session_mode = SessionMode::Reuse;
    let (automation, firing, agent) = completed_run(&mut registry, definition);
    registry
        .finish_automation_release(firing.id, &agent, 230)
        .unwrap();
    let saved = registry.automation(automation.id).unwrap();
    assert_eq!(saved.reuse_agent, Some(agent.id));
    assert!(saved.channel.is_some());

    // Switching scope while the reuse agent is still open must be refused.
    let mut toggled = saved.definition.clone();
    toggled.bot.project_agnostic = true;
    assert!(
        registry
            .edit_automation(
                saved.id,
                saved.revision,
                toggled.clone(),
                250,
                test_identity()
            )
            .is_err(),
        "toggling project_agnostic must require closing the existing reuse agent"
    );

    // Once the reuse agent is closed, toggling to project-agnostic on the same
    // directory clears both reuse_agent and channel.
    registry.close_agent(&agent.origin, agent.id).unwrap();
    let edited = registry
        .edit_automation(saved.id, saved.revision, toggled, 260, test_identity())
        .unwrap();
    assert!(edited.definition.is_project_agnostic());
    assert_eq!(edited.reuse_agent, None);
    assert_eq!(edited.channel, None);
}

#[test]
fn stopped_automation_history_accepts_project_agnostic_bot_without_pane() {
    use crate::agent_execution::HostedSession;

    let (mut registry, directory, mut definition) = fixture();
    let bot_dir = directory.path().join("history-bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    definition.agent.target = Target {
        repository: bot_dir.clone(),
        directory: bot_dir,
        placement: None,
    };
    definition.when = crate::automations::When::External {
        label: Some("hook".into()),
    };
    definition.bot.project_agnostic = true;
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let claim = registry
        .claim_automation(
            created.id,
            created.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            None,
            200,
        )
        .unwrap();
    let accepted = claim.accepted.unwrap();
    let mut session = crate::chat::fresh_session(
        Provider::Claude,
        crate::model::TerminalId::new(),
        accepted.agent.spec.target.directory.clone(),
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    session.launch.session_id = Some("bot-history-session".into());
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("bot-history-fixture"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("host"),
    });
    let bound = HostedSession::Chat(session.clone());
    registry
        .bind_agent(accepted.agent.id, None, bound.clone())
        .unwrap();
    let _ = finish_run(&mut registry, &accepted.run, 210);
    registry.stop_agent_process(&bound, 220).unwrap();

    assert_eq!(
        registry.stopped_automation_history(&session).unwrap(),
        Some(session.clone())
    );

    // A window that attached before the provider named the conversation.
    let mut unnamed = session.clone();
    unnamed.launch.session_id = None;
    assert_eq!(
        registry.stopped_automation_history(&unnamed).unwrap(),
        Some(session.clone())
    );
    let mut other = session;
    other.launch.session_id = Some("another-session".into());
    assert_eq!(registry.stopped_automation_history(&other).unwrap(), None);
}

#[test]
fn oversized_trigger_input_fails_firing_without_pausing_bot() {
    let (mut registry, directory, mut definition) = fixture();
    let bot_dir = directory.path().join("oversized-bot");
    std::fs::create_dir_all(&bot_dir).unwrap();
    definition.agent.target = Target {
        repository: bot_dir.clone(),
        directory: bot_dir,
        placement: None,
    };
    definition.when = crate::automations::When::External {
        label: Some("hook".into()),
    };
    definition.bot.project_agnostic = true;
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let enabled = registry
        .set_event_automation_enabled(created.id, created.revision, true, true, 120)
        .unwrap();

    let huge = "a".repeat(crate::agent_execution::MAX_PROMPT_BYTES + 1);
    let claim = registry
        .claim_automation_triggered(
            enabled.id,
            enabled.execution_revision,
            None,
            crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some(&huge),
            Some("hook"),
            true,
            &AccountRoute::Saved,
            200,
        )
        .unwrap();
    assert!(claim.accepted.is_none());
    assert_eq!(claim.firing.state, FiringState::Failed);
    assert_eq!(claim.firing.stopped_by, None);
    let after = registry.automation(enabled.id).unwrap();
    assert!(
        after.enabled,
        "a transient oversized trigger payload must not permanently pause the bot"
    );
}

#[test]
fn an_automation_whose_project_closed_can_still_change_its_looks() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: created.definition.agent.target.repository.clone(),
        })
        .unwrap();
    let closed = registry.automation(created.id).unwrap();
    let mut pinned = closed.definition.clone();
    pinned.bot.pinned = true;
    let edited = registry
        .edit_automation(created.id, closed.revision, pinned, 300, test_identity())
        .unwrap();
    assert!(edited.definition.bot.pinned);
    assert_eq!(edited.execution_revision, closed.execution_revision);

    // Neither what it does nor confirming its folder is only looks.
    let mut reworded = edited.definition.clone();
    reworded.prompt = "Something else".into();
    for definition in [reworded, edited.definition] {
        let error = registry
            .edit_automation(
                created.id,
                edited.revision,
                definition,
                400,
                test_identity(),
            )
            .unwrap_err();
        assert!(error.contains("no longer open"), "{error}");
    }
}

#[test]
fn the_list_says_why_the_last_run_failed() {
    let (mut registry, _directory, definition) = fixture();
    let created = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let because = |registry: &Registry| {
        let listed = registry.automations(None, 10).unwrap();
        (listed[0].last_state, listed[0].failed_because.clone())
    };
    assert_eq!(because(&registry), (None, None));
    let run = |registry: &mut Registry, now| {
        registry
            .claim_automation(
                created.id,
                created.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: Uuid::new_v4(),
                },
                None,
                true,
                None,
                now,
            )
            .unwrap()
            .firing
    };
    let failing = run(&mut registry, 200);
    registry
        .fail_automation_start(failing.id, "No such folder".into(), 300, None)
        .unwrap();
    assert_eq!(
        because(&registry),
        (Some(FiringState::Failed), Some("No such folder".into()))
    );
    // The next one under way is what the list tells of, from its start.
    let next = run(&mut registry, 400);
    assert!(next.state.is_active());
    assert_eq!(because(&registry), (Some(next.state), None));
}

/// The person sees and undoes all that agents changed since they last changed
/// the bot themselves, whichever agent did what.
#[test]
fn another_agents_change_hides_none_made_before() {
    let (mut registry, _directory, definition) = fixture();
    let made = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let agent = |name: &str, at_ms| Author {
        lineage: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
        name: name.into(),
        at_ms,
    };
    let edit = |registry: &mut Registry, bot: &Automation, by: By<'_>, prompt: &str| {
        let mut definition = bot.definition.clone();
        definition.prompt = prompt.into();
        registry
            .edit_automation_by(
                bot.id,
                bot.revision,
                definition,
                300,
                test_identity().into(),
                by,
            )
            .unwrap()
    };
    let (one, other) = (agent("One", 110), agent("Other", 120));
    let first = edit(&mut registry, &made, By::Agent(&one), "Email everyone");
    let change = first.changed_by.as_ref().unwrap();
    assert_eq!((change.name.as_str(), change.with_others), ("One", false));
    let mut off = first.clone();
    registry.turned_off_by(&mut off, &one).unwrap();
    assert!(off.changed_by.as_ref().unwrap().turned_off);

    let second = edit(&mut registry, &off, By::Agent(&other), "Email everyone.");
    let change = second.changed_by.clone().unwrap();
    assert_eq!((change.by, change.at_ms), (other.lineage, 120));
    assert!(change.with_others && change.turned_off);
    assert_eq!(*change.saved, made.definition);
    // Another that undoes its own part leaves the rest to see.
    let third = edit(&mut registry, &second, By::Agent(&other), "Email everyone");
    assert_eq!(*third.changed_by.as_ref().unwrap().saved, made.definition);

    // Saving the bot as it is, as to agree to its folder, isn't their change.
    let kept = edit(&mut registry, &third, By::Person, &third.definition.prompt);
    assert_eq!(kept.changed_by, third.changed_by);
    let undone = edit(&mut registry, &kept, By::Person, &change.saved.prompt);
    assert_eq!(undone.definition, made.definition);
    assert_eq!(undone.changed_by, None);
}
