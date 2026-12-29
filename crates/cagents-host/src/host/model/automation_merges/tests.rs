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

/// Each owes the merges since it was given and turned on, whatever becomes of
/// the bot's other triggers.
#[test]
fn each_merge_trigger_listens_from_when_it_was_given() {
    let (mut registry, _directory, target) = fixture();
    let daily = |hour| {
        When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour, minute: 0 },
            timezone: "UTC".into(),
        })
    };
    let merges = |scope| When::PullRequestMerged { scope };
    let mut bot = definition(target.clone(), daily(9));
    let own = bot.add_trigger(merges(PromptScope::Project)).unwrap();
    let bot = registry.create_automation(bot, 100, identity()).unwrap();
    let switch = |registry: &mut Registry, enabled, now| {
        let saved = registry.automation(bot.id).unwrap();
        let scheduled = enabled && saved.definition.has_schedule();
        let next = scheduled.then(|| crate::automations::Occurrence {
            due_ms: 1_000_000,
            local: "2026-12-01T09:00".into(),
        });
        match next {
            Some(_) => registry.set_automation_enabled(bot.id, saved.revision, next, true, now),
            None => {
                registry.set_event_automation_enabled(bot.id, saved.revision, enabled, true, now)
            }
        }
        .unwrap();
    };
    let armed = |registry: &Registry| -> Vec<_> {
        let listeners = registry.merge_listeners().unwrap();
        let mut armed: Vec<_> = listeners
            .iter()
            .map(|listener| (listener.trigger, listener.armed_ms))
            .collect();
        armed.sort_unstable();
        armed
    };
    let edit = |registry: &mut Registry, now, change: &dyn Fn(&mut Definition)| {
        let saved = registry.automation(bot.id).unwrap();
        let mut definition = saved.definition;
        change(&mut definition);
        let edited = registry
            .edit_automation(bot.id, saved.revision, definition, now, identity())
            .unwrap();
        assert!(!edited.enabled, "it starts in another way than was agreed");
        assert!(registry.merge_listeners().unwrap().is_empty());
        switch(registry, true, now + 50);
    };
    switch(&mut registry, true, 500);
    assert_eq!(armed(&registry), [(own, 500)]);

    // Another one listens only from when it is on.
    edit(&mut registry, 600, &|bot| {
        bot.add_trigger(merges(PromptScope::Everywhere)).unwrap();
    });
    let every = own + 1;
    assert_eq!(armed(&registry), [(own, 500), (every, 650)]);
    // The one for the project goes first, and a merge starts the bot once.
    assert_eq!(registry.merge_listeners().unwrap()[0].trigger, own);

    // The first trigger changed, and then removed, changes nothing for them.
    edit(&mut registry, 700, &|bot| {
        bot.edit_trigger(1, daily(10)).unwrap()
    });
    assert_eq!(armed(&registry), [(own, 500), (every, 650)]);
    edit(&mut registry, 800, &|bot| bot.remove_trigger(1).unwrap());
    assert_eq!(armed(&registry), [(own, 500), (every, 650)]);
    edit(&mut registry, 900, &|bot| bot.remove_trigger(own).unwrap());
    assert_eq!(armed(&registry), [(every, 650)]);

    // Turned off by the person, it owes nothing from before.
    switch(&mut registry, false, 1_000);
    switch(&mut registry, true, 1_100);
    assert_eq!(armed(&registry), [(every, 1_100)]);
}

/// A release that knows no merges, permission prompts or steward queue leaves
/// them on a bot that something else starts first.
#[test]
fn other_triggers_and_their_ids_survive_a_downgrade() {
    let (mut registry, directory, target) = fixture();
    let mut bot = definition(
        target,
        When::Schedule(Schedule {
            pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
            timezone: "UTC".into(),
        }),
    );
    let scope = PromptScope::Project;
    for when in [
        When::External { label: None },
        When::PullRequestMerged { scope },
        When::StewardQueue { scope, at_once: 2 },
    ] {
        bot.add_trigger(when).unwrap();
    }
    let bot = registry.create_automation(bot, 100, identity()).unwrap();
    let mut without = bot.definition;
    without.remove_trigger(2).unwrap();
    let bot = registry
        .edit_automation(bot.id, bot.revision, without, 150, identity())
        .unwrap();
    let ids: Vec<_> = bot.definition.triggers().map(|(id, _)| id).collect();
    assert_eq!(ids, [1, 3, 4]);
    let path = directory.path().join("model.sqlite3");
    drop(registry);
    let older = super::super::AUTOMATION_TRIGGERS_SCHEMA - 1;
    Registry::downgrade_at(&path, older).unwrap();
    let mut registry = Registry::at(&path).unwrap();
    let back = registry.automation(bot.id).unwrap();
    assert_eq!(back.definition, bot.definition);
    let mut other = back.definition;
    assert_eq!(
        other.add_trigger(When::External { label: None }).unwrap(),
        5
    );
    registry
        .edit_automation(bot.id, back.revision, other, 200, identity())
        .unwrap();
}
