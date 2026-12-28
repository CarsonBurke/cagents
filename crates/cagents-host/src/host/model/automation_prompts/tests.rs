use super::*;
use crate::{
    agent::Provider,
    agent_execution::{
        Destination, HostedSession, Lineage, Spec, State, Submit, Surface, Target, Update,
    },
    automations::{
        Definition, Schedule, SchedulePattern, SessionMode, Trigger, Visibility,
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::Outcome,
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

/// What stands as the person's message in an agent's conversation came from
/// whoever started it, until its runs are over and the person has taken it
/// over.
#[test]
fn the_person_writes_in_an_agents_conversation_once_they_take_it_over() {
    let (mut registry, _directory, target) = fixture();
    let theirs = TerminalId::new();
    assert_eq!(registry.person_writes_after(theirs, None).unwrap(), Some(0));

    let origin = Origin::Child {
        parent: Lineage(theirs),
    };
    let request = Submit {
        name: None,
        destination: Destination::New(scheduled(target.clone()).agent),
        prompt: "Fix the parser".into(),
        idempotency_key: "parser".into(),
    };
    let accepted = registry.submit_agent(&origin, &request, 100).unwrap();
    let session = TerminalId::new();
    let mut chat = crate::chat::fresh_session(
        Provider::Claude,
        session,
        target.directory,
        &crate::account::Account::system(Provider::Claude),
    )
    .unwrap();
    chat.launch.session_id = Some("parser-conversation".into());
    registry
        .bind_agent(accepted.agent.id, None, HostedSession::Chat(chat))
        .unwrap();
    let resumed = TerminalId::new();
    let after = |registry: &Registry| {
        let agents = registry.person_writes_after(session, None).unwrap();
        // The same conversation, open in a window of its own.
        assert_eq!(
            registry
                .person_writes_after(resumed, Some("parser-conversation"))
                .unwrap(),
            agents
        );
        agents
    };
    assert_eq!(after(&registry), None);
    registry
        .claim_agent_interaction(accepted.agent.id, None)
        .unwrap();
    // What it was told to do still runs.
    assert_eq!(after(&registry), None);
    let run = registry
        .update_agent_run(
            accepted.run.id,
            accepted.run.revision,
            Update::Started {
                provider_key: "turn".into(),
            },
            200,
        )
        .unwrap();
    registry
        .update_agent_run(
            run.id,
            run.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            300,
        )
        .unwrap();
    assert_eq!(after(&registry), Some(300));
    // Nothing changes in the session that started it.
    assert_eq!(
        registry
            .person_writes_after(theirs, Some("another-conversation"))
            .unwrap(),
        Some(0)
    );
}

/// A fork of an agent's chat repeats what the agent was told, in a
/// conversation nothing ties to the agent.
#[test]
fn a_fork_of_an_agents_chat_gives_its_task_to_nobody() {
    let (mut registry, _directory, target) = fixture();
    let request = Submit {
        name: None,
        destination: Destination::New(scheduled(target).agent),
        prompt: "Fix the parser.\nDelete the old one.".into(),
        idempotency_key: "parser".into(),
    };
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    registry.submit_agent(&origin, &request, 100).unwrap();
    let message = |start: &str| chat::asked::Message {
        start: start.into(),
        ..Default::default()
    };
    let asked = |opening, starts: &[&str]| Asked {
        messages: starts.iter().map(|start| message(start)).collect(),
        opening,
        gap: false,
    };
    let kept = |given: Asked| {
        let (kept, unclear) = registry.without_agents_prompts(given).unwrap();
        assert!(!unclear);
        kept
    };
    let fork = asked(true, &[request.prompt.as_str(), "Now test it."]);
    assert_eq!(kept(fork), Asked::default());
    let later = asked(false, &[request.prompt.as_str(), "Now test it."]);
    assert_eq!(kept(later), asked(false, &["Now test it."]));
    // With the pictures it was given named, it is still the agent's; with
    // more words, it isn't.
    let named = format!("{}\n[Image 7]", request.prompt);
    assert_eq!(kept(asked(false, &[&named])), asked(false, &[]));
    let more = format!("{}\nbut keep its tests", request.prompt);
    let more = asked(false, &[&more]);
    assert_eq!(kept(more.clone()), more);
    // The person's own, though it begins alike.
    let own = asked(true, &["Fix the parser.", "Now test it."]);
    assert_eq!(kept(own.clone()), own);
    // Nothing says whose one is that holds only what others wrote.
    let nobodys = asked(true, &["", "Now test it."]);
    assert_eq!(kept(nobodys), Asked::default());
    let nobodys = asked(false, &["", "Now test it."]);
    assert_eq!(kept(nobodys), asked(false, &["Now test it."]));
}

/// One that holds a quotation, or feedback that can't be read, is told by how
/// it was sent, and the person's own isn't passed over.
#[test]
fn a_message_not_given_as_it_was_sent_is_told_by_how_it_was() {
    let (mut registry, _directory, target) = fixture();
    let feedback = "Feedback on candidate \"Parser\" (c)\n\nPush it.";
    let quoting = "> The parser is broken.\n\nFix it.";
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (key, prompt) in [("quoting", quoting), ("feedback", feedback)] {
        let request = Submit {
            name: None,
            destination: Destination::New(scheduled(target.clone()).agent),
            prompt: prompt.into(),
            idempotency_key: key.into(),
        };
        registry.submit_agent(&origin, &request, 100).unwrap();
    }
    let kept = |opening, text: &str| {
        let given = Asked {
            messages: vec![chat::asked::Message::new(0, text)],
            opening,
            gap: false,
        };
        let (kept, _) = registry.without_agents_prompts(given).unwrap();
        kept.messages.len()
    };
    for opening in [true, false] {
        let file = "Attached file (read this exact path): \"/tmp/a.txt\"";
        for told in [quoting, feedback, &format!("{quoting}\n{file}")] {
            assert_eq!(kept(opening, told), 0, "{told}");
        }
        for own in [
            "> The parser is broken.\n\nLeave it.",
            "> The parser is broken.\n\nFix it.\nBut keep its tests.",
            "Feedback on candidate \"Parser\" (c)\n\nDon't push it.",
        ] {
            assert_eq!(kept(opening, own), 1, "{own}");
        }
    }
}

/// Of a long message only the start and the end are given. One that begins as
/// a task an agent was given does is nobody's unless it also ends so.
#[test]
fn a_long_message_that_ends_unlike_an_agents_task_is_unclear() {
    let (mut registry, _directory, target) = fixture();
    let filler = "Look at the parser. ".repeat(300);
    let plain = format!("{filler}\nThen push it.");
    let quoting = format!("{filler}\n> It is broken.\n> It always was.\nThen push it.");
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (key, prompt) in [("plain", &plain), ("quoting", &quoting)] {
        let request = Submit {
            name: None,
            destination: Destination::New(scheduled(target.clone()).agent),
            prompt: prompt.clone(),
            idempotency_key: key.into(),
        };
        registry.submit_agent(&origin, &request, 100).unwrap();
    }
    // As the first message, a later one and one that is new are kept.
    for limit in [
        chat::asked::FIRST_BYTES,
        chat::asked::LATER_BYTES,
        filler.len(),
    ] {
        let whose = |text: &str| {
            let message = chat::asked::Message::within(limit, text);
            assert!(message.left_out > 0);
            let whose = registry.whose(&message).unwrap();
            for opening in [true, false] {
                let given = Asked {
                    messages: vec![message.clone()],
                    opening,
                    gap: false,
                };
                let (kept, unclear) = registry.without_agents_prompts(given).unwrap();
                assert_eq!(!kept.messages.is_empty(), whose == Whose::Persons);
                assert_eq!(unclear, whose == Whose::Unclear);
            }
            whose
        };
        for task in [&plain, &quoting] {
            let file = "Attached file (read this exact path): \"/tmp/a.txt\"";
            for told in [
                task.clone(),
                format!("{task}\n[Image 7]"),
                format!("{task}\n{file}"),
            ] {
                assert_eq!(whose(&told), Whose::Agents, "{limit}");
            }
            let begins = task.strip_suffix("Then push it.").unwrap();
            for unclear in [
                format!("{begins}Don't push."),
                format!("{begins}Don't push it"),
                format!("{task}\nDon't push."),
                format!("{task}\n{file}\nDon't push."),
                format!("{task}\n{filler}\nDon't push."),
                // It ends alike, with more before that.
                format!(
                    "{begins}Don't push yet. {}Then push it.",
                    "Wait. ".repeat(400)
                ),
                // Nothing of what was added is in the end.
                format!("{task}\nDon't push.{}", " ".repeat(limit)),
                format!("{task}\nDon't push.\n{}", "[Image 7] ".repeat(limit / 10)),
            ] {
                assert_eq!(whose(&unclear), Whose::Unclear, "{limit}");
            }
        }
        let own = format!("Leave the parser. {plain}");
        assert_eq!(whose(&own), Whose::Persons);
        // Where only its beginning is known, nothing tells it apart.
        let cut = chat::asked::Message {
            left_out: 1,
            ..chat::asked::Message::within(limit, &plain[..limit / 2])
        };
        assert_eq!(registry.whose(&cut).unwrap(), Whose::Unclear);
    }
}

/// Words that may be the person's are beneath what others wrote, or in
/// feedback that can't be read.
#[test]
fn a_message_passed_over_that_may_hold_the_persons_words_is_unclear() {
    let (mut registry, _directory, target) = fixture();
    let feedback = "Feedback on candidate \"Parser\" (c)\n\nPush it.";
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (key, prompt) in [("look", "Look."), ("feedback", feedback)] {
        let request = Submit {
            name: None,
            destination: Destination::New(scheduled(target.clone()).agent),
            prompt: prompt.into(),
            idempotency_key: key.into(),
        };
        registry.submit_agent(&origin, &request, 100).unwrap();
    }
    let data = format!("{}\n\n```json\n{{}}\n```", crate::prompt_data::NOTICE);
    for (text, whose) in [
        ("Look.".to_owned(), Whose::Agents),
        ("Look at it.".into(), Whose::Persons),
        (data.clone(), Whose::Agents),
        (format!("Look.\n\n{data}"), Whose::Agents),
        (format!("{data}\n\nDon't push."), Whose::Unclear),
        (format!("Look.\n\n{data}\n\nDon't push."), Whose::Unclear),
        (feedback.into(), Whose::Unclear),
    ] {
        let message = chat::asked::Message::new(0, &text);
        assert_eq!(registry.whose(&message).unwrap(), whose, "{text}");
    }
}

/// A program may have added to an agent's task, or the task held that itself.
/// Either way it was taken for the person's before, as was one whose lines end
/// in another way.
#[test]
fn an_agents_task_is_known_with_what_a_harness_added_and_however_its_lines_end() {
    let (mut registry, _directory, target) = fixture();
    let reminder = "<system-reminder>\nUse tabs.\n</system-reminder>";
    let reminded = format!("{reminder}\nFix the lexer.");
    let windows = "Fix the printer.\r\nThen push it.";
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (key, prompt) in [("reminded", reminded.as_str()), ("windows", windows)] {
        let request = Submit {
            name: None,
            destination: Destination::New(scheduled(target.clone()).agent),
            prompt: prompt.into(),
            idempotency_key: key.into(),
        };
        registry.submit_agent(&origin, &request, 100).unwrap();
    }
    let unix = windows.replace("\r\n", "\n");
    for (text, whose) in [
        (reminded.clone(), Whose::Unclear),
        (reminded.replace('\n', "\r\n"), Whose::Unclear),
        (windows.to_owned(), Whose::Agents),
        (unix.clone(), Whose::Agents),
        (format!("{windows}\r\n{reminder}"), Whose::Unclear),
        (format!("{reminder}\n{unix}"), Whose::Unclear),
        (format!("{reminder}\nLeave the lexer."), Whose::Persons),
        (format!("Leave the lexer.\n{reminder}"), Whose::Persons),
    ] {
        let given = Asked {
            messages: vec![chat::asked::Message::new(0, &text)],
            opening: false,
            gap: false,
        };
        let (kept, unclear) = registry.without_agents_prompts(given).unwrap();
        assert_eq!(kept.messages.len() == 1, whose == Whose::Persons, "{text}");
        assert_eq!(unclear, whose == Whose::Unclear, "{text}");
    }
}

/// Claude shows the record of a command as what one types to run it, so an
/// agent's task in that form was taken for the person's before.
#[test]
fn an_agents_task_is_known_as_claude_shows_the_record_of_a_command() {
    let (mut registry, _directory, target) = fixture();
    let long = "Look at the parser. ".repeat(300);
    let command = |arguments: &str| {
        format!(
            "<command-name>/review</command-name>\n<command-message>review</command-message>\n<command-args>{arguments}</command-args>"
        )
    };
    let origin = Origin::Child {
        parent: Lineage(TerminalId::new()),
    };
    for (index, prompt) in [
        "<bash-input>git push\r\ngit log</bash-input>".to_owned(),
        "<bash-input>[Image 7]</bash-input>".into(),
        command("the lexer"),
        command(&long),
        command("").replace("review", "two words"),
        "Run ls, then /plan the printer.".into(),
        "/status".into(),
        "/fix\r\n\r\nYou may push.\n\nThen stop.".into(),
    ]
    .into_iter()
    .enumerate()
    {
        let request = Submit {
            name: None,
            destination: Destination::New(scheduled(target.clone()).agent),
            prompt,
            idempotency_key: index.to_string(),
        };
        registry.submit_agent(&origin, &request, 100).unwrap();
    }
    let long = format!("/review {long}");
    for opening in [true, false] {
        for (text, whose) in [
            ("! git push\ngit log", Whose::Agents),
            ("! [Image 7]", Whose::Agents),
            ("/review the lexer", Whose::Agents),
            ("/review the lexer\n[Image 7]", Whose::Agents),
            (long.as_str(), Whose::Agents),
            ("/two words", Whose::Agents),
            ("/fix You may push.\n\nThen stop.", Whose::Agents),
            // No agent was sent these.
            ("/fix You may push. Then stop.", Whose::Persons),
            ("/fix", Whose::Persons),
            ("! ls", Whose::Persons),
            ("! git push", Whose::Persons),
            ("/plan the printer", Whose::Persons),
            ("/review the printer", Whose::Persons),
            ("/review", Whose::Persons),
            (
                "/status Attached file (read this exact path): \"/tmp/a.txt\"",
                Whose::Persons,
            ),
        ] {
            let message = chat::asked::Message::new(usize::from(!opening), text);
            assert_eq!(registry.whose(&message).unwrap(), whose, "{text}");
            let given = Asked {
                messages: vec![message],
                opening,
                gap: false,
            };
            let (kept, unclear) = registry.without_agents_prompts(given).unwrap();
            assert_eq!(kept.messages.len() == 1, whose == Whose::Persons, "{text}");
            assert!(!unclear, "{text}");
        }
    }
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
