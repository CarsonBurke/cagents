use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Spec, Surface, Target},
    automations::{
        Definition, Firing, Schedule, SchedulePattern, SessionMode, Trigger, Visibility,
        merges::Merge,
    },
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
            name: "Merge fixture".into(),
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

fn definition(target: Target, when: When) -> Definition {
    Definition {
        name: "Tidy merged worktrees".into(),
        prompt: "Check the worktree".into(),
        agent: Spec {
            provider: Provider::Claude,
            account: None,
            target,
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        when,
        builtin: None,
        bot: Default::default(),
        visibility: Some(Visibility::Headless),
        session_mode: SessionMode::Fresh,
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: None,
    }
}

fn on_merges(target: Target) -> Definition {
    definition(
        target,
        When::PullRequestMerged {
            scope: PromptScope::Project,
        },
    )
}

fn merge(project: &std::path::Path, number: u64) -> Merge {
    Merge {
        project: project.to_owned(),
        repository: "me/repo".into(),
        number,
        title: format!("Pull request {number}"),
        url: format!("https://github.com/me/repo/pull/{number}"),
        merged_at: "2026-12-01T10:00:00Z".into(),
        merged_ms: 1_000,
        worktree: project.join(".worktrees").join(number.to_string()),
        branch: format!("branch-{number}"),
        uncommitted: Some(false),
    }
}

fn claim(registry: &mut Registry, id: Uuid, merge: &Merge, now: u64) -> Result<Firing, String> {
    let revision = registry.automation(id).unwrap().execution_revision;
    registry
        .claim_automation(
            id,
            revision,
            None,
            merge.trigger(Uuid::new_v4()),
            None,
            false,
            Some(&merge.input()),
            now,
        )
        .map(|claimed| claimed.firing)
}

#[test]
fn an_automation_listens_for_merges_from_the_moment_it_is_turned_on() {
    let (mut registry, _directory, target) = fixture();
    let scheduled = registry
        .create_automation(
            definition(
                target.clone(),
                When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
            ),
            100,
            identity(),
        )
        .unwrap();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    // Created off, as every automation an event starts is.
    assert!(registry.merge_listeners().unwrap().is_empty());

    let on = registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 500)
        .unwrap();
    let listeners = registry.merge_listeners().unwrap();
    assert_eq!(listeners.len(), 1, "only the one a merge starts listens");
    assert_eq!(listeners[0].id, automation.id);
    assert_eq!(listeners[0].armed_ms, 500);
    assert_eq!(listeners[0].execution_revision, on.execution_revision);
    assert!(listeners[0].covers(&target.repository));
    assert!(!listeners[0].covers(std::path::Path::new("/elsewhere")));
    assert!(!listeners[0].busy);
    assert_ne!(listeners[0].id, scheduled.id);

    // Off and on again, it listens from the later time.
    let off = registry
        .set_event_automation_enabled(automation.id, on.revision, false, false, 600)
        .unwrap();
    assert!(registry.merge_listeners().unwrap().is_empty());
    registry
        .set_event_automation_enabled(automation.id, off.revision, true, true, 900)
        .unwrap();
    assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 900);
}

#[test]
fn renaming_a_listening_automation_keeps_when_it_listens_from() {
    let (mut registry, _directory, target) = fixture();
    let scheduled = registry
        .create_automation(
            definition(
                target.clone(),
                When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
            ),
            100,
            identity(),
        )
        .unwrap();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    let on = registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 200)
        .unwrap();
    let renamed = Definition {
        name: "Check merged worktrees".into(),
        ..on.definition.clone()
    };
    let edited = registry
        .edit_automation(automation.id, on.revision, renamed, 300, identity())
        .unwrap();
    assert!(edited.enabled);
    assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 200);

    // Changing what starts one needs it turned on again, and only then
    // does it listen.
    let switched = registry
        .edit_automation(
            scheduled.id,
            scheduled.revision,
            on_merges(target.clone()),
            400,
            identity(),
        )
        .unwrap();
    assert!(!switched.enabled);
    assert_eq!(registry.merge_listeners().unwrap().len(), 1);
}

#[test]
fn a_merge_starts_an_automation_once_whatever_its_edits_or_history() {
    let (mut registry, _directory, target) = fixture();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    let on = registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 200)
        .unwrap();
    let merged = merge(&target.repository, 7);
    let firing = claim(&mut registry, automation.id, &merged, 300).unwrap();
    assert!(matches!(
        firing.trigger,
        Trigger::PullRequestMerged { number: 7, ref repository, .. } if repository == "me/repo"
    ));
    assert_eq!(
        registry
            .merges_started(
                automation.id,
                &[
                    merged.occurrence(),
                    merge(&target.repository, 8).occurrence()
                ]
            )
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![merged.occurrence()]
    );
    // Turned off and on, a new edit of it, the same merge starts nothing.
    let off = registry
        .set_event_automation_enabled(automation.id, on.revision, false, false, 400)
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, off.revision, true, true, 500)
        .unwrap();
    let again = claim(&mut registry, automation.id, &merged, 600);
    assert!(again.is_err(), "{again:?}");
    // Its history keeps the one run.
    let history = registry
        .automation_history(Some(automation.id), None, 10)
        .unwrap();
    assert_eq!(history.firings.len(), 1);
}

#[test]
fn a_merge_during_a_run_waits_rather_than_being_skipped() {
    let (mut registry, _directory, target) = fixture();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 200)
        .unwrap();
    let first = claim(
        &mut registry,
        automation.id,
        &merge(&target.repository, 1),
        300,
    )
    .unwrap();
    assert!(registry.merge_listeners().unwrap()[0].busy);
    let second = merge(&target.repository, 2);
    let refused = claim(&mut registry, automation.id, &second, 301);
    assert_eq!(refused.unwrap_err(), "An earlier run is still active");
    // Nothing recorded it: no skipped run, and it can still start.
    let history = registry
        .automation_history(Some(automation.id), None, 10)
        .unwrap();
    assert_eq!(
        history
            .firings
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>(),
        vec![first.id]
    );
    assert!(
        registry
            .merges_started(automation.id, &[second.occurrence()])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn only_an_automation_a_merge_starts_takes_a_merge() {
    let (mut registry, _directory, target) = fixture();
    let scheduled = registry
        .create_automation(
            definition(
                target.clone(),
                When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
            ),
            100,
            identity(),
        )
        .unwrap();
    assert!(
        claim(
            &mut registry,
            scheduled.id,
            &merge(&target.repository, 1),
            200
        )
        .is_err()
    );
    let off = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    assert!(claim(&mut registry, off.id, &merge(&target.repository, 1), 200).is_err());
}

#[test]
fn an_automation_a_merge_starts_survives_a_downgrade_as_history_and_returns_to_offer() {
    let (mut registry, directory, target) = fixture();
    let scheduled = registry
        .create_automation(
            definition(
                target.clone(),
                When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
            ),
            100,
            identity(),
        )
        .unwrap();
    let check = registry
        .add_builtin(
            Uuid::new_v4(),
            builtin::default(builtin::MERGED_WORKTREES, target.clone()).unwrap(),
            identity(),
            Default::default(),
            110,
        )
        .unwrap();
    let on = registry
        .set_event_automation_enabled(check.id, check.revision, true, true, 120)
        .unwrap();
    let merged = merge(&target.repository, 7);
    let request = Uuid::new_v4();
    let firing = registry
        .claim_automation(
            check.id,
            on.execution_revision,
            None,
            merged.trigger(request),
            None,
            false,
            Some(&merged.input()),
            130,
        )
        .unwrap()
        .firing;
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    let older = super::super::AUTOMATION_MERGES_SCHEMA - 1;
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
    let kept = json("SELECT record FROM automations WHERE id=?1", scheduled.id);
    assert_eq!(kept["definition"]["schedule"]["timezone"], "UTC");
    // An older daemon knows no merges: it reads as removed, off, with a
    // schedule it never runs on, and no built-in it doesn't know.
    let deleted: Option<i64> = db
        .query_row(
            "SELECT deleted_ms FROM automations WHERE id=?1",
            [check.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(deleted.is_some());
    let removed = json("SELECT record FROM automations WHERE id=?1", check.id);
    assert_eq!(removed["enabled"], false);
    assert!(removed["definition"]["schedule"].is_object());
    assert!(removed["definition"].get("pull_request_merged").is_none());
    assert!(removed["definition"].get("builtin").is_none());
    let summary = json("SELECT summary FROM automations WHERE id=?1", check.id);
    assert!(summary.get("event").is_none());
    assert!(summary.get("builtin").is_none());
    let revision = json(
        "SELECT definition FROM automation_revisions WHERE automation=?1 ORDER BY revision DESC LIMIT 1",
        check.id,
    );
    assert!(revision.get("pull_request_merged").is_none());
    let history = json(
        "SELECT record FROM automation_firings WHERE id=?1",
        firing.id,
    );
    assert_eq!(history["trigger"]["manual"]["request"], request.to_string());
    let offered_again: bool = db
        .query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM automation_builtins_added WHERE key=?1)",
            [builtin::MERGED_WORKTREES],
            |row| row.get(0),
        )
        .unwrap();
    assert!(offered_again);
    for name in [
        "automation_merge_arms",
        "automation_merge_starts",
        "automation_merge_arm_added",
        "automation_merge_arm",
        "automation_merge_disarm",
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                [name],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!exists, "{name} is dropped");
    }
    drop(db);

    // Upgraded again, the schedule reads as it was saved and the built-in
    // can be added again.
    let registry = Registry::at(&path).unwrap();
    assert_eq!(
        registry.automation(scheduled.id).unwrap().definition,
        scheduled.definition
    );
    assert!(registry.automation(check.id).is_err());
    assert!(!registry.builtin_added(builtin::MERGED_WORKTREES).unwrap());
}

/// A merge starts an automation once, so a start refused with nothing sent
/// keeps that one run rather than using it up.
#[test]
fn a_merge_whose_run_is_refused_is_tried_again_and_runs_once() {
    let (mut registry, _directory, target) = fixture();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 500)
        .unwrap();
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_run BEFORE INSERT ON main.agent_runs
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    let merged = merge(&target.repository, 7);
    let refused = claim(&mut registry, automation.id, &merged, 1_000).unwrap();
    assert_eq!(refused.retry_cause(), Some("refused"));

    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_run")
        .unwrap();
    let crate::host::model::automations::SlotRetry::Started(_) =
        registry.retry_automation_slot(refused.id, 2_000).unwrap()
    else {
        panic!("the merge's run starts once nothing refuses it");
    };
    // The same merge seen again starts nothing.
    let _ = claim(&mut registry, automation.id, &merged, 3_000);
    let (runs, prompt): (usize, String) = registry
        .db
        .query_row(
            "SELECT count(*), json_extract(request, '$.prompt') FROM agent_runs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(runs, 1);
    assert!(prompt.ends_with(&merged.input()), "{prompt}");
}

/// No later try could send a prompt that is too long, so the automation says
/// so and stops, rather than keep the merges after this one waiting.
#[test]
fn a_merge_that_makes_the_prompt_too_long_pauses_with_a_notice() {
    let (mut registry, _directory, target) = fixture();
    let mut definition = on_merges(target.clone());
    definition.prompt = "x".repeat(crate::agent_execution::MAX_PROMPT_BYTES);
    let automation = registry
        .create_automation(definition, 100, identity())
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 500)
        .unwrap();
    let merged = merge(&target.repository, 7);
    let refused = claim(&mut registry, automation.id, &merged, 1_000).unwrap();
    assert_eq!(refused.state, crate::automations::FiringState::Failed);
    assert!(refused.diagnostic.unwrap().contains("at most"));
    let saved = registry.automation(automation.id).unwrap();
    assert!(!saved.enabled);
    assert_eq!(saved.active_firing, None);
    let notices = registry.pending_automation_notifications(10).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].event().cause,
        crate::automations::LifecycleCause::StartPaused
    );
    assert_eq!(registry.untold_wait(900_000).unwrap(), None);

    // It still owes that merge, and any since it was turned on: once the
    // person has seen to the prompt, both start it.
    let shorter = Definition {
        prompt: "Check the worktree".into(),
        ..saved.definition.clone()
    };
    let edited = registry
        .edit_automation(automation.id, saved.revision, shorter, 2_000, identity())
        .unwrap();
    assert!(registry.merge_listeners().unwrap().is_empty());
    let on = registry
        .set_event_automation_enabled(automation.id, edited.revision, true, true, 900_000)
        .unwrap();
    assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 500);
    assert!(
        registry
            .merges_started(automation.id, &[merged.occurrence()])
            .unwrap()
            .is_empty()
    );
    let again = claim(&mut registry, automation.id, &merged, 900_001).unwrap();
    assert_ne!(again.id, refused.id);
    assert_eq!(again.state, crate::automations::FiringState::Accepted);
    assert_eq!(
        registry
            .merges_started(automation.id, &[merged.occurrence()])
            .unwrap()
            .len(),
        1
    );
    assert!(claim(&mut registry, automation.id, &merged, 900_002).is_err());

    // Turned off by the person, it owes nothing from before it is on again.
    let off = registry
        .set_event_automation_enabled(automation.id, on.revision, false, false, 900_003)
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, off.revision, true, true, 900_004)
        .unwrap();
    assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 900_004);
}

/// Its run was accepted and could not be launched, with nothing sent.
#[test]
fn a_merge_whose_launch_stopped_its_automation_starts_it_once_it_is_on_again() {
    let (mut registry, _directory, target) = fixture();
    let automation = registry
        .create_automation(on_merges(target.clone()), 100, identity())
        .unwrap();
    registry
        .set_event_automation_enabled(automation.id, automation.revision, true, true, 500)
        .unwrap();
    let merged = merge(&target.repository, 7);
    let first = claim(&mut registry, automation.id, &merged, 1_000).unwrap();
    let run = first.run.expect("it was accepted");
    registry
        .fail_automation_start(
            first.id,
            "Its folder is gone".into(),
            1_001,
            Some(crate::automations::StartProblem::Folder),
        )
        .unwrap();
    let stopped = registry.automation(automation.id).unwrap();
    assert!(!stopped.enabled);
    registry
        .set_event_automation_enabled(automation.id, stopped.revision, true, true, 900_000)
        .unwrap();
    assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 500);
    let again = claim(&mut registry, automation.id, &merged, 900_001).unwrap();
    assert_eq!(again.state, crate::automations::FiringState::Accepted);
    assert_ne!(again.run.expect("a run of its own"), run);
}

/// Merges it was stopped for before it came to listen for others aren't owed.
#[test]
fn a_stopped_automation_given_another_trigger_or_project_listens_from_when_it_is_on_again() {
    for moves in [false, true] {
        let (mut registry, _directory, target) = fixture();
        let mut definition = on_merges(target.clone());
        definition.prompt = "x".repeat(crate::agent_execution::MAX_PROMPT_BYTES);
        let automation = registry
            .create_automation(definition.clone(), 100, identity())
            .unwrap();
        registry
            .set_event_automation_enabled(automation.id, automation.revision, true, true, 500)
            .unwrap();
        claim(
            &mut registry,
            automation.id,
            &merge(&target.repository, 7),
            1_000,
        )
        .unwrap();
        let stopped = registry.automation(automation.id).unwrap();
        assert!(!stopped.enabled);
        if moves {
            let elsewhere = target.repository.join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            registry
                .apply(&ModelEdit::OpenProject {
                    repository: elsewhere.clone(),
                    name: "Another project".into(),
                    kind: ProjectKind::Folder,
                })
                .unwrap();
            definition.agent.target = Target {
                repository: elsewhere.clone(),
                directory: elsewhere,
                placement: None,
            };
        } else {
            definition.when = When::PullRequestMerged {
                scope: PromptScope::Everywhere,
            };
        }
        let edited = registry
            .edit_automation(
                automation.id,
                stopped.revision,
                definition,
                2_000,
                identity(),
            )
            .unwrap();
        registry
            .set_event_automation_enabled(automation.id, edited.revision, true, true, 3_000)
            .unwrap();
        assert_eq!(registry.merge_listeners().unwrap()[0].armed_ms, 3_000);
    }
}
