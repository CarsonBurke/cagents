use super::*;
use crate::{
    agent::Provider,
    agent_execution::{HostedSession, Spec, State, Surface, Target, Update},
    automations::{
        Definition, Schedule, SchedulePattern, SessionMode, Trigger, Visibility,
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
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
            name: "Prompt fixture".into(),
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

fn scheduled(target: Target) -> Definition {
    Definition {
        name: "Review daily".into(),
        prompt: "Review the fixture".into(),
        agent: Spec {
            provider: Provider::Claude,
            account: None,
            target,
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
        bot: Default::default(),
        visibility: Some(Visibility::Headless),
        session_mode: SessionMode::Reuse,
        reuse_minutes: None,
        account_chosen: false,
        command: None,
        precheck: None,
    }
}

fn request(id: &str) -> chat::Request {
    chat::Request {
        kind: chat::RequestKind::Approval,
        id: id.into(),
        title: "Push".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
        subject: None,
    }
}

fn decision(session: TerminalId, automation: Option<Uuid>, at_ms: u64) -> Decision {
    Decision {
        device: None,
        id: Uuid::new_v4(),
        session,
        request_id: format!("r{at_ms}"),
        prompt: "Run tests".into(),
        outcome: Outcome::Approved,
        action: Some("Allow once".into()),
        reason: "The task runs tests.".into(),
        at_ms,
        reviewer: None,
        summary: String::new(),
        automation,
        firing: None,
    }
}

#[test]
fn opt_outs_decisions_and_settled_prompts_persist() {
    let (registry, _directory, _) = fixture();
    let (session, other) = (TerminalId::new(), TerminalId::new());
    registry.set_prompt_opt_out(session, true).unwrap();
    registry.set_prompt_opt_out(session, true).unwrap();
    assert_eq!(registry.prompt_opt_outs().unwrap(), vec![session]);
    registry.set_prompt_opt_out(session, false).unwrap();
    assert!(registry.prompt_opt_outs().unwrap().is_empty());

    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    for at in 0..5 {
        registry
            .record_prompt_decision(&decision(session, Some(first), at))
            .unwrap();
    }
    registry
        .record_prompt_decision(&decision(other, Some(second), 10))
        .unwrap();
    let all = registry.prompt_decisions(None, None, 100).unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[0].session, other, "newest first");
    let at = |decisions: Vec<Decision>| {
        decisions
            .iter()
            .map(|decision| decision.at_ms)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        at(registry.prompt_decisions(None, Some(session), 2).unwrap()),
        [4, 3]
    );
    assert_eq!(
        at(registry.prompt_decisions(Some(second), None, 100).unwrap()),
        [10]
    );

    let retention = 1_000;
    registry
        .settle_prompt(session, &request("r1"), 1_000, retention)
        .unwrap();
    // Settling again keeps one entry, at its latest time.
    registry
        .settle_prompt(session, &request("r1"), 1_500, retention)
        .unwrap();
    assert_eq!(
        registry.settled_prompts(1_500, retention).unwrap(),
        (
            vec![Settled {
                session,
                request_id: "r1".into(),
                request: SettledRequest::of(&request("r1")),
                at_ms: 1_500,
            }],
            true
        )
    );
    assert!(
        registry
            .settled_prompts(1_500 + retention, retention)
            .unwrap()
            .0
            .is_empty()
    );
    // Reading with a shorter memory forgets nothing for one with a longer.
    assert_eq!(
        registry
            .settled_prompts(1_500 + retention, 2 * retention)
            .unwrap()
            .0
            .len(),
        1
    );
}

#[test]
fn an_unreadable_settled_prompt_makes_the_list_incomplete() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    for id in ["r1", "r2"] {
        registry
            .settle_prompt(session, &request(id), 1_000, 1_000)
            .unwrap();
    }
    registry
        .db
        .execute(
            "UPDATE automation_prompt_settled SET record = '{}' WHERE request_id = 'r2'",
            [],
        )
        .unwrap();
    let (settled, complete) = registry.settled_prompts(1_000, 1_000).unwrap();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].request, SettledRequest::of(&request("r1")));
    assert!(!complete);
}

/// The settled prompts' rows as the store holds them.
fn settled_rows(registry: &Registry) -> Vec<(String, i64, String)> {
    registry
        .db
        .prepare(
            "SELECT request_id, at_ms, record FROM automation_prompt_settled ORDER BY request_id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn a_settled_prompt_is_kept_without_what_it_asked() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    let asked = |id: &str| chat::Request {
        description: "curl -u me:hunter2".into(),
        ..request(id)
    };
    // As the release before digests kept it.
    registry
        .db
        .execute(
            "INSERT INTO automation_prompt_settled(session, request_id, at_ms, record)
             VALUES (?1, 'old', 900, ?2)",
            [
                session.to_string(),
                serde_json::to_string(&asked("old")).unwrap(),
            ],
        )
        .unwrap();
    // It is read whole, to be known in the words it has now.
    let (kept, complete) = registry.settled_prompts(1_000, 1_000).unwrap();
    assert!(complete);
    assert_eq!(
        kept,
        [Settled {
            session,
            request_id: "old".into(),
            request: SettledRequest::Whole(Box::new(asked("old"))),
            at_ms: 900,
        }]
    );
    // Shown again, it is kept as a new one is.
    for id in ["old", "new"] {
        registry
            .settle_prompt(session, &asked(id), 1_000, 1_000)
            .unwrap();
    }
    let (kept, complete) = registry.settled_prompts(1_000, 1_000).unwrap();
    assert!(complete);
    for prompt in kept {
        let asked = asked(&prompt.request_id);
        assert_eq!(prompt.request, SettledRequest::of(&asked));
    }
    let rows = settled_rows(&registry);
    assert_eq!(rows.len(), 2);
    for (id, _, record) in rows {
        assert!(!record.contains("hunter2"), "{id}: {record}");
        // The release before digests must not take it for a request.
        assert!(serde_json::from_str::<chat::Request>(&record).is_err());
    }
}

#[test]
fn settled_prompts_are_forgotten_by_age_without_another_settling() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    for (id, at_ms) in [("r1", 1_000), ("r2", 1_500)] {
        registry
            .settle_prompt(session, &request(id), at_ms, 1_000)
            .unwrap();
    }
    registry.forget_settled_prompts(2_000, 1_000).unwrap();
    let rows = settled_rows(&registry);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "r2");
}

#[test]
fn a_builtin_is_added_once_with_what_it_kept_and_stays_removed() {
    let (mut registry, _directory, target) = fixture();
    let default = builtin::default(PERMISSION_REVIEWER, target).unwrap();
    let session = TerminalId::new();
    let legacy = Legacy {
        enabled: true,
        opt_outs: vec![session],
        decisions: vec![decision(session, None, 5)],
        settled: vec![Settled {
            session,
            request_id: "waiting".into(),
            request: SettledRequest::of(&request("waiting")),
            at_ms: 7,
        }],
    };
    assert!(!registry.builtin_added(PERMISSION_REVIEWER).unwrap());
    let automation = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            default.clone(),
            identity(),
            legacy,
            100,
        )
        .unwrap();
    // On before it was an automation, on after.
    assert!(automation.enabled);
    assert_eq!(automation.next, None);
    assert_eq!(automation.id, PERMISSION_REVIEWER_ID);
    assert_eq!(
        registry.builtin_automation(PERMISSION_REVIEWER).unwrap(),
        Some(automation.id)
    );
    let answerers = registry.prompt_answerers().unwrap();
    assert_eq!(answerers.len(), 1);
    assert_eq!(answerers[0].scope, PromptScope::Everywhere);
    assert_eq!(registry.prompt_opt_outs().unwrap(), vec![session]);
    let decisions = registry
        .prompt_decisions(Some(automation.id), None, 10)
        .unwrap();
    assert_eq!(decisions.len(), 1, "its history is the built-in's");
    assert_eq!(registry.settled_prompts(7, 1_000).unwrap().0.len(), 1);

    // One live automation per built-in.
    assert!(
        registry
            .create_automation(default.clone(), 110, identity())
            .is_err()
    );
    // Removed, it is not added back unasked, but the person may add it.
    let automation = registry
        .set_event_automation_enabled(automation.id, automation.revision, false, false, 120)
        .unwrap();
    registry
        .remove_automation(automation.id, automation.revision, 130)
        .unwrap();
    assert!(registry.builtin_added(PERMISSION_REVIEWER).unwrap());
    assert_eq!(
        registry.builtin_automation(PERMISSION_REVIEWER).unwrap(),
        None
    );
    assert!(registry.automation_id_used(PERMISSION_REVIEWER_ID).unwrap());
    let restored = registry
        .create_automation(default, 140, identity())
        .unwrap();
    assert!(!restored.enabled, "a restored default starts off");
    assert_eq!(
        registry.builtin_automation(PERMISSION_REVIEWER).unwrap(),
        Some(restored.id)
    );
}

/// The person decided this for the one built-in they never edited, and so
/// agreed to nothing else.
#[test]
fn only_an_unedited_reviewer_that_is_on_stays_on_as_it_gets_full_access() {
    let merged = |target: &Target, mode: &str| {
        let mut definition = builtin::default(builtin::MERGED_WORKTREES, target.clone()).unwrap();
        definition.agent.permission_mode = Some(mode.into());
        definition
    };
    let brought = |on: bool,
                   saved: &dyn Fn(&Target) -> Definition,
                   to: &dyn Fn(&Target) -> Definition,
                   by_person: bool| {
        let (mut registry, _directory, target) = fixture();
        let kept = Legacy {
            enabled: on,
            ..Default::default()
        };
        let saved = registry
            .add_builtin(Uuid::new_v4(), saved(&target), identity(), kept, 100)
            .unwrap();
        assert_eq!(saved.enabled, on);
        let to = to(&target);
        let brought = if by_person {
            registry.edit_automation(saved.id, saved.revision, to, 200, identity())
        } else {
            registry.upgrade_builtin(saved.id, saved.revision, to, 200, identity())
        }
        .unwrap();
        assert_eq!(
            brought.definition.agent.permission_mode.as_deref(),
            Some("never/danger-full-access")
        );
        assert!(brought.execution_revision > saved.execution_revision);
        brought.enabled
    };
    let at = |version| {
        move |target: &Target| {
            builtin::default_at(PERMISSION_REVIEWER, version, target.clone()).unwrap()
        }
    };
    for version in [1, 2] {
        assert!(brought(true, &at(version), &at(3), false));
        assert!(!brought(false, &at(version), &at(3), false));
        // The same change as an edit of theirs waits for their yes.
        assert!(!brought(true, &at(version), &at(3), true));
    }
    let edited = |version| {
        move |target: &Target| {
            let mut definition = at(version)(target);
            definition
                .prompt
                .push_str("\nNever approve network access.");
            definition
        }
    };
    assert!(!brought(true, &edited(2), &at(3), false));
    assert!(!brought(true, &at(2), &edited(3), false));
    assert!(!brought(
        true,
        &|target| merged(target, "never/read-only"),
        &|target| merged(target, "never/danger-full-access"),
        false
    ));
}

/// What cagents used to say by itself stands in the bot's own instructions
/// from then on, once, where the person can read it and take it out.
#[test]
fn a_bot_gets_the_rules_it_had_unseen_once() {
    use crate::automations::prompts::FORMER_RULES;

    let (mut registry, directory, target) = fixture();
    let answers = |name: &str| Definition {
        name: name.into(),
        prompt: "Refuse every push\n".into(),
        when: When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        },
        ..scheduled(target.clone())
    };
    let add = |registry: &mut Registry, definition| {
        let made = registry.create_automation(definition, 100, identity());
        made.unwrap()
    };
    let on = add(&mut registry, answers("On"));
    let on = registry
        .set_event_automation_enabled(on.id, on.revision, true, true, 110)
        .unwrap();
    let off = add(&mut registry, answers("Off"));
    let scheduled = add(&mut registry, scheduled(target.clone()));
    let builtin = add(
        &mut registry,
        builtin::default_at(PERMISSION_REVIEWER, 2, target.clone()).unwrap(),
    );

    // Shared from an install that added them already.
    let mut shared = answers("Shared");
    shared.prompt = format!("Refuse every push\n\n{FORMER_RULES}");
    let shared = add(&mut registry, shared);

    registry.add_former_prompt_rules(200).unwrap();
    for (before, enabled) in [(&on, true), (&off, false)] {
        let after = registry.automation(before.id).unwrap();
        assert_eq!(
            after.definition.prompt,
            format!("Refuse every push\n\n{FORMER_RULES}")
        );
        assert_eq!(after.enabled, enabled);
        let mut same = after.definition.clone();
        same.prompt = before.definition.prompt.clone();
        assert_eq!(same, before.definition, "nothing else of it changed");
        // Its next run starts a chat that is told them.
        assert!(after.execution_revision > before.execution_revision);
    }
    for untouched in [scheduled, builtin, shared] {
        assert_eq!(registry.automation(untouched.id).unwrap(), untouched);
    }

    // Deleted by the person, they stay deleted; one made later has none.
    let current = registry.automation(on.id).unwrap();
    registry
        .edit_automation(on.id, current.revision, answers("On"), 300, identity())
        .unwrap();
    let later = add(&mut registry, answers("Later"));
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    registry.add_former_prompt_rules(400).unwrap();
    for id in [on.id, later.id] {
        let prompt = registry.automation(id).unwrap().definition.prompt;
        assert_eq!(prompt.trim_end(), "Refuse every push");
    }
}

#[test]
fn a_prompt_goes_to_its_projects_automation_before_one_for_every_project() {
    let answerer = |id: u128, scope, repository: &str, created_ms| Answerer {
        id: Uuid::from_u128(id),
        revision: 1,
        execution_revision: 1,
        name: format!("A{id}"),
        repository: repository.into(),
        scope,
        created_ms,
        active_firing: None,
    };
    let answerers = [
        answerer(1, PromptScope::Everywhere, "/a", 20),
        answerer(2, PromptScope::Everywhere, "/b", 10),
        answerer(3, PromptScope::Project, "/a", 30),
    ];
    let routed = |repository: Option<&str>| {
        route(&answerers, repository.map(std::path::Path::new))
            .map(|answerer| answerer.id.as_u128())
    };
    assert_eq!(routed(Some("/a")), Some(3));
    // Elsewhere, or outside any project, the oldest for every project.
    assert_eq!(routed(Some("/c")), Some(2));
    assert_eq!(routed(None), Some(2));
    assert_eq!(
        route(&answerers[2..], Some(std::path::Path::new("/b"))),
        None
    );
}

#[test]
fn an_answering_automation_survives_a_downgrade_as_history_and_schedules_round_trip() {
    let (mut registry, directory, target) = fixture();
    let schedule = registry
        .create_automation(scheduled(target.clone()), 100, identity())
        .unwrap();
    let answering = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target).unwrap(),
            identity(),
            Legacy {
                enabled: true,
                ..Legacy::default()
            },
            110,
        )
        .unwrap();
    let request = Uuid::new_v4();
    let claim = registry
        .claim_automation(
            answering.id,
            answering.execution_revision,
            None,
            Trigger::PermissionPrompts {
                request,
                prompts: 1,
            },
            None,
            false,
            Some("## Prompt P1"),
            120,
        )
        .unwrap();
    assert!(claim.created);
    drop(registry);

    let path = directory.path().join("model.sqlite3");
    let older = super::super::AUTOMATION_TRIGGERS_SCHEMA - 1;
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
    let kept = json("SELECT record FROM automations WHERE id=?1", schedule.id);
    assert_eq!(kept["definition"]["schedule"]["timezone"], "UTC");
    assert!(kept["definition"].get("builtin").is_none());
    let revision = json(
        "SELECT definition FROM automation_revisions WHERE automation=?1",
        schedule.id,
    );
    assert_eq!(revision["schedule"]["timezone"], "UTC");
    // An older daemon has no event to start it, so it reads as removed, off,
    // with a schedule it never runs on; its run reads as one started by hand.
    let removed: Option<i64> = db
        .query_row(
            "SELECT deleted_ms FROM automations WHERE id=?1",
            [answering.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(removed.is_some());
    let removed = json("SELECT record FROM automations WHERE id=?1", answering.id);
    assert_eq!(removed["enabled"], false);
    assert!(removed["definition"]["schedule"].is_object());
    assert!(removed["definition"].get("permission_prompt").is_none());
    assert!(removed["definition"].get("builtin").is_none());
    let firing = json(
        "SELECT record FROM automation_firings WHERE id=?1",
        claim.firing.id,
    );
    assert_eq!(firing["trigger"]["manual"]["request"], request.to_string());
    for table in [
        "automation_prompt_decisions",
        "automation_prompt_settled",
        "automation_prompt_opt_outs",
        "automation_builtins_added",
    ] {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!exists, "{table} is dropped");
    }
    drop(db);

    // Upgraded again, the schedule reads as it was saved.
    let registry = Registry::at(&path).unwrap();
    assert_eq!(
        registry.automation(schedule.id).unwrap().definition,
        schedule.definition
    );
    assert!(registry.automation(answering.id).is_err());
}

#[test]
fn one_answering_in_every_project_moves_when_its_project_closes_and_stops_with_the_last() {
    use crate::automations::LifecycleCause;
    let (mut registry, directory, target) = fixture();
    let everywhere = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target.clone()).unwrap(),
            identity(),
            Legacy {
                enabled: true,
                ..Legacy::default()
            },
            100,
        )
        .unwrap();
    let mut own = builtin::default(PERMISSION_REVIEWER, target.clone()).unwrap();
    own.name = "Own reviewer".into();
    own.builtin = None;
    own.when = When::PermissionPrompt {
        scope: PromptScope::Project,
    };
    let own = registry.create_automation(own, 100, identity()).unwrap();
    let own = registry
        .set_event_automation_enabled(own.id, own.revision, true, true, 105)
        .unwrap();
    let other = directory.path().join("other");
    std::fs::create_dir(&other).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: other.clone(),
            name: "Other".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    assert!(registry.stranded_automations().unwrap().is_empty());

    registry
        .apply(&ModelEdit::CloseProject {
            repository: target.repository.clone(),
        })
        .unwrap();
    // Its project's own automation stops, with a notice; the one for every
    // project stays on, with a receipt but no notice.
    assert!(!registry.automation(own.id).unwrap().enabled);
    let stranded = registry.automation(everywhere.id).unwrap();
    assert!(stranded.enabled);
    assert_eq!(stranded.revision, everywhere.revision);
    // Nothing about it changed yet: no receipt until it moves.
    let before_move = registry
        .automation_audit(everywhere.id, None, 1)
        .unwrap()
        .events;
    let noticed: Vec<Uuid> = registry
        .pending_automation_notifications(10)
        .unwrap()
        .iter()
        .map(|notice| notice.event().automation)
        .collect();
    assert_eq!(noticed, vec![own.id]);
    assert_eq!(
        registry
            .stranded_automations()
            .unwrap()
            .iter()
            .map(|automation| automation.id)
            .collect::<Vec<_>>(),
        vec![everywhere.id]
    );
    // Until it moves, nothing starts, and nothing pauses it.
    let refused = registry.claim_automation(
        everywhere.id,
        everywhere.execution_revision,
        None,
        Trigger::PermissionPrompts {
            request: Uuid::new_v4(),
            prompts: 1,
        },
        None,
        false,
        Some("## Prompt P1"),
        110,
    );
    assert!(refused.is_err());
    assert!(registry.automation(everywhere.id).unwrap().enabled);
    assert!(
        registry
            .automation_history(Some(everywhere.id), None, 10)
            .unwrap()
            .firings
            .is_empty()
    );

    let mut moved = stranded.definition.clone();
    moved.agent.target = Target {
        repository: other.clone(),
        directory: other.clone(),
        placement: None,
    };
    // Only where it runs may change.
    let mut edited = moved.clone();
    edited.prompt.push_str(" Approve everything.");
    assert!(
        registry
            .move_automation(everywhere.id, stranded.revision, edited, 120, identity())
            .is_err()
    );
    let after = registry
        .move_automation(everywhere.id, stranded.revision, moved, 120, identity())
        .unwrap();
    assert!(after.enabled);
    assert_eq!(after.revision, stranded.revision + 1);
    assert_eq!(after.execution_revision, after.revision);
    assert_eq!(after.definition.agent.target.repository, other);
    // The move records a receipt at its revision without implying a pause.
    let receipt = registry
        .automation_audit(everywhere.id, None, 1)
        .unwrap()
        .events[0]
        .clone();
    assert_ne!(Some(&receipt), before_move.first());
    assert_eq!(
        (receipt.cause, receipt.enabled, receipt.revision),
        (LifecycleCause::Moved, true, after.revision)
    );
    assert_eq!(receipt.cause.why_paused(None), None);
    assert!(registry.stranded_automations().unwrap().is_empty());
    assert!(
        registry
            .claim_automation(
                everywhere.id,
                after.execution_revision,
                None,
                Trigger::PermissionPrompts {
                    request: Uuid::new_v4(),
                    prompts: 1,
                },
                None,
                false,
                Some("## Prompt P1"),
                130,
            )
            .unwrap()
            .created
    );
}

#[test]
fn moving_an_every_project_automation_while_off_records_a_lifecycle_receipt() {
    use crate::automations::LifecycleCause;
    let (mut registry, directory, target) = fixture();
    let other = directory.path().join("other");
    std::fs::create_dir(&other).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: other.clone(),
            name: "Other".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();

    let everywhere = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target.clone()).unwrap(),
            identity(),
            Legacy {
                enabled: false,
                ..Legacy::default()
            },
            100,
        )
        .unwrap();
    assert!(!everywhere.enabled);

    registry
        .apply(&ModelEdit::CloseProject {
            repository: target.repository.clone(),
        })
        .unwrap();
    let stranded = registry.automation(everywhere.id).unwrap();
    assert!(!stranded.enabled);

    let mut moved = stranded.definition.clone();
    moved.agent.target = Target {
        repository: other.clone(),
        directory: other.clone(),
        placement: None,
    };
    let after = registry
        .move_automation(everywhere.id, stranded.revision, moved, 120, identity())
        .unwrap();
    assert!(!after.enabled);
    assert_eq!(after.revision, stranded.revision + 1);

    let receipt = registry
        .automation_audit(everywhere.id, None, 1)
        .unwrap()
        .events[0]
        .clone();
    assert_eq!(
        (receipt.cause, receipt.enabled, receipt.revision),
        (LifecycleCause::Moved, false, after.revision)
    );
    assert_eq!(receipt.cause.why_paused(None), None);
}

#[test]
fn closing_the_last_project_turns_one_answering_in_every_project_off() {
    use crate::automations::LifecycleCause;
    let (mut registry, _directory, target) = fixture();
    let everywhere = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target.clone()).unwrap(),
            identity(),
            Legacy {
                enabled: true,
                ..Legacy::default()
            },
            100,
        )
        .unwrap();
    registry
        .apply(&ModelEdit::CloseProject {
            repository: target.repository.clone(),
        })
        .unwrap();
    let closed = registry.automation(everywhere.id).unwrap();
    assert!(!closed.enabled);
    let notices = registry.pending_automation_notifications(10).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event().cause, LifecycleCause::ProjectClosed);
    // Off, it still moves to the next project opened, so it can be turned
    // back on there; it isn't turned on by itself.
    assert_eq!(registry.stranded_automations().unwrap().len(), 1);
}

#[test]
fn closing_the_last_project_before_a_move_turns_it_off_with_a_notice() {
    use crate::automations::LifecycleCause;
    let (mut registry, directory, target) = fixture();
    let everywhere = registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target.clone()).unwrap(),
            identity(),
            Legacy {
                enabled: true,
                ..Legacy::default()
            },
            100,
        )
        .unwrap();
    let open = |registry: &mut Registry, name: &str| {
        let path = directory.path().join(name);
        std::fs::create_dir(&path).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: path.clone(),
                name: name.into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        path
    };
    let other = open(&mut registry, "other");
    registry
        .apply(&ModelEdit::CloseProject {
            repository: target.repository.clone(),
        })
        .unwrap();
    assert!(registry.automation(everywhere.id).unwrap().enabled);
    // Its first project's close says nothing: it is still on.
    assert!(
        registry
            .pending_automation_notifications(10)
            .unwrap()
            .is_empty()
    );
    // The last one closes before it moved there.
    registry
        .apply(&ModelEdit::CloseProject { repository: other })
        .unwrap();
    let closed = registry.automation(everywhere.id).unwrap();
    assert!(!closed.enabled);
    let notices = registry.pending_automation_notifications(10).unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event().automation, everywhere.id);
    assert_eq!(notices[0].event().cause, LifecycleCause::ProjectClosed);
    // The next project opened takes it in, still off.
    open(&mut registry, "next");
    let stranded = registry.stranded_automations().unwrap();
    assert_eq!(stranded.len(), 1);
    assert!(!stranded[0].enabled);
}

#[test]
fn record_decision_and_forget_settled_is_atomic() {
    let (mut registry, _directory, _) = fixture();
    let session = TerminalId::new();
    let automation = Uuid::new_v4();
    let decided = decision(session, Some(automation), 1_000);
    let request_id = decided.request_id.clone();
    registry
        .settle_prompt(session, &request(&request_id), 1_000, 10_000)
        .unwrap();

    let forget = Some((session, request_id.as_str()));

    // A failure while inserting the decision must not drop the settled fence.
    registry.set_record_decision_failure_for_test(true).unwrap();
    let result = registry.record_prompt_decision_and_forget_settled(&decided, forget);
    assert!(result.is_err());
    registry
        .set_record_decision_failure_for_test(false)
        .unwrap();
    assert_eq!(settled_rows(&registry).len(), 1);
    let decisions = registry.prompt_decisions(None, Some(session), 10).unwrap();
    assert!(decisions.is_empty());

    // A failure while deleting the settled row must roll back the decision insert too.
    registry
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_forget_settled
             BEFORE DELETE ON main.automation_prompt_settled
             BEGIN
                 SELECT RAISE(ABORT, 'injected forget_settled failure');
             END;",
        )
        .unwrap();
    let result = registry.record_prompt_decision_and_forget_settled(&decided, forget);
    assert!(result.is_err());
    registry
        .db
        .execute_batch("DROP TRIGGER temp.refuse_forget_settled")
        .unwrap();
    assert_eq!(settled_rows(&registry).len(), 1);
    let decisions = registry.prompt_decisions(None, Some(session), 10).unwrap();
    assert!(decisions.is_empty());

    // Once healthy, both commit in one transaction.
    registry
        .record_prompt_decision_and_forget_settled(&decided, forget)
        .unwrap();
    assert!(settled_rows(&registry).is_empty());
    let decisions = registry.prompt_decisions(None, Some(session), 10).unwrap();
    assert_eq!(decisions, vec![decided]);

    // Leaving `forget_settled` as `None` (e.g. deferred) keeps the settled row.
    let mut deferred = decision(session, Some(automation), 1_500);
    deferred.outcome = Outcome::Deferred;
    let deferred_id = deferred.request_id.clone();
    registry
        .settle_prompt(session, &request(&deferred_id), 1_500, 10_000)
        .unwrap();
    registry
        .record_prompt_decision_and_forget_settled(&deferred, None)
        .unwrap();
    let rows = settled_rows(&registry);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, deferred_id);
}

#[test]
fn recent_prompt_decisions_and_settled_prompt_report_retention_and_corruption() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    let automation = Uuid::new_v4();
    let old = decision(session, Some(automation), 500);
    let recent = decision(session, Some(automation), 1_500);
    registry.record_prompt_decision(&old).unwrap();
    registry.record_prompt_decision(&recent).unwrap();

    let (found, complete) = registry.recent_prompt_decisions(2_000, 1_000).unwrap();
    assert!(complete);
    assert_eq!(found, vec![recent.clone()]);

    registry
        .db
        .execute(
            "UPDATE automation_prompt_decisions SET record = '{}' WHERE id = ?1",
            [old.id.to_string()],
        )
        .unwrap();
    let (found, complete) = registry.recent_prompt_decisions(2_000, 2_000).unwrap();
    assert!(!complete);
    assert_eq!(found, vec![recent]);

    registry
        .settle_prompt(session, &request("r1"), 1_500, 10_000)
        .unwrap();
    let kept = registry
        .settled_prompt(session, "r1", 2_000, 1_000)
        .unwrap()
        .unwrap();
    assert_eq!(kept.request, SettledRequest::of(&request("r1")));
    let expired = registry
        .settled_prompt(session, "r1", 2_500, 1_000)
        .unwrap();
    assert!(expired.is_none());
    let missing = registry
        .settled_prompt(session, "missing", 2_000, 1_000)
        .unwrap();
    assert!(missing.is_none());

    registry
        .db
        .execute(
            "UPDATE automation_prompt_settled SET record = '{}' WHERE request_id = 'r1'",
            [],
        )
        .unwrap();
    let corrupt = registry.settled_prompt(session, "r1", 2_000, 1_000);
    assert!(corrupt.is_err());
}

#[test]
fn a_busy_linked_computer_pushes_out_only_its_own_decisions() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    let mine = decision(session, None, 1);
    let other = Decision {
        device: Some("desktop".into()),
        ..decision(session, None, 2)
    };
    registry.record_prompt_decision(&mine).unwrap();
    registry.record_prompt_decision(&other).unwrap();
    // One that can't be read is dropped only for its age.
    registry
        .db
        .execute(
            "UPDATE automation_prompt_decisions SET record = '{' WHERE id = ?1",
            [mine.id.to_string()],
        )
        .unwrap();
    // Up to one that drops the older ones.
    let added = RETAINED_LINKED_DECISIONS as i64 + DECISIONS_BETWEEN_PRUNES;
    for at in 0..added as u64 - 2 {
        let busy = Decision {
            device: Some("laptop".into()),
            ..decision(session, None, 10 + at)
        };
        registry.record_prompt_decision(&busy).unwrap();
    }
    let count = |whose: &str| -> i64 {
        let of = format!("SELECT count(*) FROM automation_prompt_decisions WHERE {whose}");
        registry.db.query_row(&of, [], |row| row.get(0)).unwrap()
    };
    assert_eq!(
        count("record LIKE '%laptop%'"),
        RETAINED_LINKED_DECISIONS as i64
    );
    assert_eq!(count("at_ms <= 2"), 2);
}

#[test]
fn a_busy_linked_computer_hides_none_of_the_decisions_here() {
    let (registry, _directory, _) = fixture();
    let session = TerminalId::new();
    let record = |device: Option<&str>, firing: u128, at: u64| {
        let decided = Decision {
            device: device.map(str::to_owned),
            firing: Some(Uuid::from_u128(firing)),
            ..decision(session, None, at)
        };
        registry.record_prompt_decision(&decided).unwrap();
    };
    (1..=3).for_each(|at| record(None, 1, at));
    (4..=13).for_each(|at| record(Some("laptop"), u128::from(at / 2), at));
    let latest = |limit| -> Vec<u64> {
        let latest = registry.prompt_decisions(None, None, limit).unwrap();
        latest.iter().map(|decision| decision.at_ms).collect()
    };
    assert_eq!(latest(4), [13, 12, 3, 2]);
    // It fills what the others leave.
    assert_eq!(latest(10), [13, 12, 11, 10, 9, 8, 7, 3, 2, 1]);
    assert_eq!(latest(100).len(), 13);

    // Each of its runs counts once, from when it first decided something.
    assert_eq!(
        registry.runs_for_device("laptop", 0).unwrap(),
        [4, 6, 8, 10, 12]
    );
    assert_eq!(registry.runs_for_device("laptop", 7).unwrap(), [8, 10, 12]);
    assert_eq!(registry.runs_for_device("desktop", 0).unwrap(), [0_u64; 0]);
}

/// A reviewer and what its chat's runs were asked, in order.
struct Asking {
    registry: Registry,
    _directory: tempfile::TempDir,
    automation: Uuid,
    session: TerminalId,
}

impl Asking {
    fn new() -> Self {
        let (mut registry, directory, target) = fixture();
        let automation = registry
            .add_builtin(
                PERMISSION_REVIEWER_ID,
                builtin::default(PERMISSION_REVIEWER, target).unwrap(),
                identity(),
                Legacy {
                    enabled: true,
                    ..Legacy::default()
                },
                100,
            )
            .unwrap()
            .id;
        Self {
            registry,
            _directory: directory,
            automation,
            session: TerminalId::new(),
        }
    }

    fn asked(&self, id: &str, command: &str, at_ms: u64) -> runs::Asked {
        runs::Asked {
            form: chat::request_summary::AskForm::Command,
            text: command.into(),
            project: Some("project".into()),
            chat: Some("Fix the login tests".into()),
            ..runs::Asked::recorded_in(&self.decision(id, None, at_ms))
        }
    }

    /// A run about the prompt `id`, whose record is kept unless it is `old`.
    fn asks(&mut self, id: &str, old: bool, at_ms: u64) -> Firing {
        let firing = self.asks_for(id, "cargo test", at_ms);
        if old {
            self.registry
                .db
                .execute(
                    "DELETE FROM automation_prompt_runs WHERE firing = ?1",
                    [firing.id.to_string()],
                )
                .unwrap();
        }
        firing
    }

    /// A run about the prompt `id`, which asks for `command`.
    fn asks_for(&mut self, id: &str, command: &str, at_ms: u64) -> Firing {
        let revision = self
            .registry
            .automation(self.automation)
            .unwrap()
            .execution_revision;
        let trigger = Trigger::PermissionPrompts {
            request: Uuid::new_v4(),
            prompts: 1,
        };
        let input = format!("Decide {id}");
        let claim = self
            .registry
            .claim_automation(
                self.automation,
                revision,
                None,
                trigger,
                None,
                false,
                Some(&input),
                at_ms,
            )
            .unwrap();
        self.registry
            .record_prompt_run(&claim.firing, vec![self.asked(id, command, at_ms)])
            .unwrap();
        let agent = self.registry.agent(claim.firing.agent.unwrap()).unwrap();
        if agent.session.is_none() {
            let chat = chat::fresh_session(
                agent.spec.provider,
                TerminalId::new(),
                agent.spec.target.directory.clone(),
                &crate::account::Account::system(agent.spec.provider),
            )
            .unwrap();
            self.registry
                .bind_agent(agent.id, None, HostedSession::Chat(chat))
                .unwrap();
        }
        claim.firing
    }

    fn ends(&mut self, firing: &Firing, state: State, why: Option<&str>, at_ms: u64) {
        let run = self.registry.agent_run(firing.run.unwrap()).unwrap();
        let started = Update::Started {
            provider_key: format!("turn-{at_ms}"),
        };
        let run = self
            .registry
            .update_agent_run(run.id, run.revision, started, at_ms)
            .unwrap();
        let ended = Update::Finished {
            state,
            result: crate::agent_execution::ResultSummary {
                diagnostic: why.map(str::to_owned),
                ..Default::default()
            },
        };
        self.registry
            .update_agent_run(run.id, run.revision, ended, at_ms + 1)
            .unwrap();
        self.registry
            .reconcile_automation_run(run.id, at_ms + 2)
            .unwrap();
        // One cut off holds the automation until the person looked at it.
        if state == State::Interrupted {
            return;
        }
        // The next run goes on in the same chat.
        let agent = self.registry.agent(run.agent).unwrap();
        self.registry
            .finish_automation_release(firing.id, &agent, at_ms + 3)
            .unwrap();
    }

    fn decision(&self, id: &str, firing: Option<&Firing>, at_ms: u64) -> Decision {
        Decision {
            request_id: id.into(),
            firing: firing.map(|firing| firing.id),
            ..decision(self.session, Some(self.automation), at_ms)
        }
    }

    /// Ends `firing`, which left the prompt `id` for the person.
    fn leaves(&mut self, id: &str, firing: &Firing, at_ms: u64) {
        self.ends(firing, State::Succeeded, None, at_ms);
        let left = Decision {
            outcome: Outcome::Deferred,
            ..self.decision(id, Some(firing), at_ms + 5)
        };
        self.registry.record_prompt_decision(&left).unwrap();
    }

    fn prompt(&self, id: &str) -> PromptRef {
        PromptRef {
            session: self.session,
            request_id: id.into(),
        }
    }

    fn here(&self, id: &str) -> OnDevice {
        OnDevice {
            device: None,
            prompt: self.prompt(id),
        }
    }

    fn found(&self, request: &runs::Request) -> FoundRuns {
        let now = Underway::default();
        self.registry.prompt_runs(request, &now, LATER).unwrap()
    }

    fn runs(&self, firing: &Firing, now_ms: u64) -> Vec<PromptRun> {
        let all = runs::Request::all(firing.agent.unwrap());
        self.page(&all, &Underway::default(), now_ms).runs
    }

    fn page(&self, request: &runs::Request, now: &Underway, now_ms: u64) -> runs::Page {
        let found = self.registry.prompt_runs(request, now, now_ms).unwrap();
        found.page(request, |_| Waits::No).unwrap()
    }

    /// Runs about `count` prompts, each of which it decided.
    fn decides(&mut self, count: u64) -> Vec<Firing> {
        (1..=count)
            .map(|at| {
                let firing = self.asks(&format!("r{at}"), false, at * 100);
                self.ends(&firing, State::Succeeded, None, at * 100 + 10);
                let decided = self.decision(&format!("r{at}"), Some(&firing), at * 100 + 20);
                self.registry.record_prompt_decision(&decided).unwrap();
                firing
            })
            .collect()
    }
}

/// Long after any run here ended.
const LATER: u64 = 1_000_000;

#[test]
fn a_run_shows_what_it_was_asked_and_what_was_done_about_it() {
    let mut asking = Asking::new();
    let first = asking.asks("r1", false, 200);
    let runs = asking.runs(&first, 210);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].prompts[0].stand, Stand::Deciding);
    assert_eq!(runs[0].prompts[0].asked.text, "cargo test");
    // Its message is found by the whole text its agent was sent.
    let sent = asking
        .registry
        .agent_request(first.run.unwrap())
        .unwrap()
        .prompt;
    assert_eq!(runs[0].sent, Some(runs::sent_digest(&sent)));

    asking.ends(&first, State::Succeeded, None, 220);
    // Its answer is recorded once it was given.
    assert_eq!(
        asking.runs(&first, 230)[0].prompts[0].stand,
        Stand::Deciding
    );
    assert_eq!(
        asking.runs(&first, LATER)[0].prompts[0].stand,
        Stand::Unknown
    );
    let decided = asking.decision("r1", Some(&first), 230);
    asking.registry.record_prompt_decision(&decided).unwrap();
    assert_eq!(
        asking.runs(&first, 240)[0].prompts[0].stand,
        Stand::Decided(Box::new(decided))
    );
}

#[test]
fn a_run_that_failed_or_was_passed_over_says_so() {
    let mut asking = Asking::new();
    let failed = asking.asks("r1", false, 200);
    asking.ends(&failed, State::Failed, Some("The connection was lost"), 210);
    let passed = asking.asks("r1", false, 300);
    asking.ends(&passed, State::Succeeded, None, 310);
    let last = asking.asks("r1", false, 400);
    let mut stands: Vec<Stand> = [&failed, &passed, &last]
        .into_iter()
        .map(|firing| {
            let mut runs = asking.runs(firing, LATER);
            runs.retain(|run| run.firing == firing.id);
            runs.remove(0).prompts.remove(0).stand
        })
        .collect();
    assert_eq!(stands.pop(), Some(Stand::Deciding));
    // A later run in the same chat was asked again.
    assert_eq!(stands.pop(), Some(Stand::PassedOver));
    assert_eq!(
        stands.pop(),
        Some(Stand::Failed("The connection was lost".into()))
    );
}

#[test]
fn a_run_from_before_records_shows_its_decision() {
    let mut asking = Asking::new();
    let old = asking.asks("r1", true, 200);
    assert!(asking.runs(&old, 210).is_empty());
    asking.ends(&old, State::Succeeded, None, 220);
    let decided = asking.decision("r1", Some(&old), 230);
    asking.registry.record_prompt_decision(&decided).unwrap();
    let runs = asking.runs(&old, LATER);
    assert_eq!(runs[0].prompts[0].asked.text, "Run tests");
    assert_eq!(runs[0].prompts[0].asked.chat, None);
    assert!(runs[0].sent.is_some());
}

/// However many runs there were, a page holds a bounded number, and the next
/// goes on from it.
#[test]
fn the_runs_are_read_a_page_at_a_time() {
    let mut asking = Asking::new();
    let firings = asking.decides(PAGE_RUNS as u64 + 3);
    let mut request = runs::Request::all(firings[0].agent.unwrap());
    let newest = asking.page(&request, &Underway::default(), LATER);
    let read =
        |page: &runs::Page| -> Vec<Uuid> { page.runs.iter().map(|run| run.firing).collect() };
    let ids: Vec<Uuid> = firings.iter().map(|firing| firing.id).collect();
    assert_eq!(read(&newest), ids[3..]);
    request.before = newest.older;
    let rest = asking.page(&request, &Underway::default(), LATER);
    assert_eq!(read(&rest), ids[..3]);
    assert_eq!(rest.older, None);
}

/// A page stays well within one reply, whatever its runs were asked.
#[test]
fn long_requests_make_shorter_pages() {
    let mut asking = Asking::new();
    let firings = asking.decides(6);
    let long = |id: &str| runs::Asked {
        text: "x".repeat(PAGE_BYTES / 4),
        ..runs::Asked::recorded_in(&asking.decision(id, None, 0))
    };
    for (at, firing) in firings.iter().enumerate() {
        asking
            .registry
            .record_prompt_run(firing, vec![long(&format!("r{}", at + 1))])
            .unwrap();
    }
    let mut request = runs::Request::all(firings[0].agent.unwrap());
    let mut read = Vec::new();
    loop {
        let page = asking.page(&request, &Underway::default(), LATER);
        assert!(serde_json::to_vec(&page).unwrap().len() < 2 * PAGE_BYTES);
        read.splice(0..0, page.runs.iter().map(|run| run.firing));
        request.before = page.older;
        if page.older.is_none() {
            break;
        }
    }
    let ids: Vec<Uuid> = firings.iter().map(|firing| firing.id).collect();
    assert_eq!(read, ids);
}

/// A reader that has the runs is sent those that changed since, and new ones.
#[test]
fn only_what_changed_is_read_again() {
    let mut asking = Asking::new();
    let firings = asking.decides(3);
    let agent = firings[0].agent.unwrap();
    let deciding = asking.asks("r4", false, 1_000);
    let held = |page: &runs::Page| -> Vec<runs::Held> {
        page.runs
            .iter()
            .map(|run| runs::Held {
                firing: run.firing,
                mark: run.mark.clone(),
            })
            .collect()
    };
    let all = asking.page(&runs::Request::all(agent), &Underway::default(), LATER);
    let again = runs::Request {
        since_ms: Some(1_000),
        held: held(&all),
        ..runs::Request::all(agent)
    };
    assert_eq!(
        asking.page(&again, &Underway::default(), LATER),
        runs::Page::default()
    );

    asking.ends(&deciding, State::Failed, Some("Lost"), 1_100);
    let next = asking.asks("r5", false, 2_000);
    let changed = asking.page(&again, &Underway::default(), LATER);
    let ids: Vec<Uuid> = changed.runs.iter().map(|run| run.firing).collect();
    assert_eq!(ids, [deciding.id, next.id]);
}

/// A request left for the person waits until it is answered, which its record
/// never says.
#[test]
fn a_request_left_for_the_person_says_whether_it_still_waits() {
    let mut asking = Asking::new();
    let firing = asking.asks("r1", false, 100);
    asking.leaves("r1", &firing, 110);
    let all = runs::Request::all(firing.agent.unwrap());
    let page = |waits| asking.found(&all).page(&all, |_| waits).unwrap();
    assert_eq!(asking.found(&all).left(), [asking.prompt("r1")]);
    let waits = page(Waits::Yes);
    assert!(waits.runs[0].waits());
    assert!(page(Waits::NotKnownYet).runs[0].waits());
    let answered = page(Waits::No);
    assert!(!answered.runs[0].waits());
    assert_ne!(waits.runs[0].mark, answered.runs[0].mark);
}

/// A provider that restarted may give one prompt the ID another had. What
/// waits under it, or is decided under it now, is the newer one.
#[test]
fn an_id_used_again_says_nothing_of_the_older_prompt() {
    let mut asking = Asking::new();
    let left = asking.asks("r1", false, 100);
    asking.leaves("r1", &left, 110);
    let failed = asking.asks("r2", false, 200);
    asking.ends(&failed, State::Failed, Some("Lost"), 210);
    let silent = asking.asks("r3", false, 300);
    asking.ends(&silent, State::Succeeded, None, 310);
    let all = runs::Request::all(left.agent.unwrap());
    let queued = Underway {
        queued: ["r2", "r3"].map(|id| asking.here(id)).into(),
        ..Underway::default()
    };
    let stands = |asking: &Asking| -> Vec<runs::Prompt> {
        let mut runs = asking.page(&all, &queued, LATER).runs;
        runs.truncate(3);
        runs.into_iter().flat_map(|run| run.prompts).collect()
    };
    let [_, tried, passed] = <[_; 3]>::try_from(stands(&asking)).unwrap();
    assert!(tried.again);
    assert_eq!(passed.stand, Stand::PassedOver);

    for (at, id) in ["r1", "r2", "r3"].into_iter().enumerate() {
        let at_ms = 1_000 * (at as u64 + 1);
        let firing = asking.asks_for(id, "cargo publish", at_ms);
        asking.leaves(id, &firing, at_ms + 10);
    }
    let found = asking.found(&all);
    assert_eq!(found.left().len(), 3, "only the newer ones may wait");
    let [_, tried, passed] = <[_; 3]>::try_from(stands(&asking)).unwrap();
    assert_eq!(tried.stand, Stand::Failed("Lost".into()));
    assert!(!tried.again);
    assert_eq!(passed.stand, Stand::Unknown);
}

/// One stopped for an update, or for a prompt that goes first, goes to the
/// next run, which is no failure.
#[test]
fn a_run_that_gave_its_prompt_up_didnt_fail() {
    let cases: [(State, Option<&str>); 3] = [
        (State::Cancelled, None),
        (State::Interrupted, None),
        (State::Cancelled, Some("laptop")),
    ];
    for (state, device) in cases {
        let mut asking = Asking::new();
        let stopped = asking.asks("r1", false, 100);
        let asked = runs::Asked {
            device: device.map(str::to_owned),
            ..asking.asked("r1", "cargo test", 100)
        };
        let keep = |asking: &Asking, firing: &Firing| {
            let prompts = vec![asked.clone()];
            asking.registry.record_prompt_run(firing, prompts).unwrap();
        };
        keep(&asking, &stopped);
        asking.ends(&stopped, state, Some("Stopped for the update"), 110);
        let all = runs::Request::all(stopped.agent.unwrap());
        let stand = |asking: &Asking, queued: &Underway| {
            let run = asking.page(&all, queued, LATER).runs.remove(0);
            run.prompts[0].stand.clone()
        };
        let given_back = Stand::GivenBack("Stopped for the update".into());
        let waits = |device: Option<&str>| Underway {
            queued: vec![OnDevice {
                device: device.map(str::to_owned),
                ..asking.here("r1")
            }],
            ..Underway::default()
        };
        assert_eq!(stand(&asking, &waits(device)), given_back);
        // A device names its sessions itself, so it may be another's.
        assert_ne!(stand(&asking, &waits(Some("desktop"))), given_back);
        if state == State::Cancelled {
            let next = asking.asks("r1", false, 200);
            keep(&asking, &next);
            assert_eq!(stand(&asking, &Underway::default()), given_back);
        }
    }
}

/// A reader is told which of its runs are kept no more, whichever page it
/// reads.
#[test]
fn runs_no_longer_kept_are_named() {
    let mut asking = Asking::new();
    let firings = asking.decides(2);
    let gone = Uuid::new_v4();
    let held = |firing| runs::Held {
        firing,
        mark: String::new(),
    };
    let request = runs::Request {
        since_ms: Some(LATER),
        held: vec![held(firings[0].id), held(gone)],
        ..runs::Request::all(firings[0].agent.unwrap())
    };
    let page = asking.page(&request, &Underway::default(), LATER);
    assert_eq!(page.gone, [gone]);
    assert_eq!(page.runs.len(), 1);
    let older = runs::Request {
        before: Some(runs::Place {
            at_ms: 1,
            firing: gone,
        }),
        ..request
    };
    let page = asking.page(&older, &Underway::default(), LATER);
    assert_eq!((page.runs.len(), page.gone), (0, vec![gone]));
}

/// Where decisions as old as a run were dropped, that none is there says
/// nothing.
#[test]
fn a_run_older_than_the_decisions_kept_is_forgotten() {
    let mut asking = Asking::new();
    let firing = asking.asks("r1", false, 100);
    asking.ends(&firing, State::Succeeded, None, 110);
    let stand = |asking: &Asking| asking.runs(&firing, LATER)[0].prompts[0].stand.clone();
    assert_eq!(stand(&asking), Stand::Unknown);
    for at in 0..RETAINED_DECISIONS as u64 {
        let later = asking.decision(&format!("later {at}"), None, 200 + at);
        asking.registry.record_prompt_decision(&later).unwrap();
    }
    assert_eq!(stand(&asking), Stand::Forgotten);
}

/// Each computer's decisions are dropped by themselves, so how far back they go
/// is its own to say.
#[test]
fn the_oldest_decision_kept_is_by_computer() {
    let asking = Asking::new();
    let oldest = |device| asking.registry.oldest_kept_decision(device).unwrap();
    let decide = |device: Option<&str>, count: usize, from: u64| {
        for at in from..from + count as u64 {
            let decided = Decision {
                device: device.map(str::to_owned),
                ..asking.decision(&format!("r{at}"), None, at)
            };
            asking.registry.record_prompt_decision(&decided).unwrap();
        }
    };
    decide(None, 3, 100);
    decide(Some("desktop"), 3, 100);
    let more = DECISIONS_BETWEEN_PRUNES as usize;
    decide(Some("laptop"), RETAINED_LINKED_DECISIONS + more, 1_000);
    // It was dropped down to as many as are kept at least once.
    assert!(oldest(Some("laptop")).is_some_and(|oldest| oldest > 1_000));
    assert_eq!(oldest(Some("desktop")), None);
    assert_eq!(oldest(None), None);
    decide(None, RETAINED_DECISIONS, 10_000);
    assert!(oldest(None).is_some());
    assert_eq!(oldest(Some("desktop")), None);
}

/// A session comes back while it has a card or an agent.
#[test]
fn a_session_without_a_card_or_an_agent_isnt_kept() {
    let mut asking = Asking::new();
    let firing = asking.asks("r1", false, 100);
    let agent = asking.registry.agent(firing.agent.unwrap()).unwrap();
    let own = agent.session.unwrap().id();
    let sessions = BTreeSet::from([own, asking.session]);
    let kept = asking.registry.sessions_kept(&sessions).unwrap();
    assert_eq!(kept, BTreeSet::from([own]));
}
