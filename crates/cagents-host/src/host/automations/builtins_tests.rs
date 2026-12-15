use super::*;

/// The Permission reviewer's file as its last release wrote it.
fn legacy_file(config: &str) -> Connection {
    legacy_tables(Connection::open_in_memory().unwrap(), config)
}

fn legacy_tables(db: Connection, config: &str) -> Connection {
    db.execute_batch(
        "CREATE TABLE config(
             key INTEGER PRIMARY KEY CHECK(key = 0),
             record TEXT NOT NULL
         ) STRICT;
         CREATE TABLE opt_outs(session TEXT PRIMARY KEY) STRICT;
         CREATE TABLE decisions(
             id TEXT PRIMARY KEY,
             session TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL
         ) STRICT;
         CREATE TABLE settled(
             session TEXT NOT NULL,
             request_id TEXT NOT NULL,
             at_ms INTEGER NOT NULL,
             record TEXT NOT NULL,
             PRIMARY KEY(session, request_id)
         ) STRICT;",
    )
    .unwrap();
    db.execute("INSERT INTO config VALUES (0, ?1)", [config])
        .unwrap();
    db
}

fn request(id: &str) -> chat::Request {
    chat::Request {
        kind: chat::RequestKind::Approval,
        id: id.into(),
        title: "Push".into(),
        description: String::new(),
        fields: Vec::new(),
        actions: Vec::new(),
    }
}

#[test]
fn what_the_permission_reviewer_kept_is_carried_over() {
    let (reviewer, retiring) = (AgentId::new(), AgentId::new());
    let db = legacy_file(&format!(
        r#"{{"enabled":true,"provider":"Codex","ttl_ms":1800000,
            "reviewer":{{"agent":"{reviewer}","last_decision_ms":5}},
            "retiring":["{retiring}"],"enabled_generation":3}}"#
    ));
    let (opted_out, answered) = (TerminalId::new(), TerminalId::new());
    db.execute("INSERT INTO opt_outs VALUES (?1)", [opted_out.to_string()])
        .unwrap();
    // A decision as it was stored, before it named the automation.
    let decision = format!(
        r#"{{"id":"{}","session":"{answered}","request_id":"r1","prompt":"Push",
            "outcome":"Approved","action":"Allow once","reason":"The task pushes.",
            "at_ms":7,"reviewer":"{reviewer}","summary":"git push"}}"#,
        uuid::Uuid::new_v4()
    );
    db.execute(
        "INSERT INTO decisions VALUES (?1, ?2, 7, ?3)",
        rusqlite::params![
            uuid::Uuid::new_v4().to_string(),
            answered.to_string(),
            decision
        ],
    )
    .unwrap();
    let now = 10 * SETTLED_RETENTION_MS;
    for (id, at) in [
        ("fresh", now - 1_000),
        ("stale", now - SETTLED_RETENTION_MS),
    ] {
        db.execute(
            "INSERT INTO settled VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                answered.to_string(),
                id,
                at as i64,
                serde_json::to_string(&request(id)).unwrap()
            ],
        )
        .unwrap();
    }

    let Kept {
        legacy,
        agents,
        reuse_minutes,
    } = read_legacy_from(&db, now).unwrap();
    assert!(legacy.enabled, "on before, on after");
    assert_eq!(agents, vec![reviewer, retiring]);
    assert_eq!(reuse_minutes, Some(30));
    assert_eq!(legacy.opt_outs, vec![opted_out]);
    assert_eq!(legacy.decisions.len(), 1);
    let decision = &legacy.decisions[0];
    assert_eq!(
        decision.automation, None,
        "named when the built-in is added"
    );
    assert_eq!(decision.reviewer, Some(reviewer));
    assert_eq!(decision.asked(), "git push");
    // Only what is still remembered stays the person's.
    assert_eq!(
        legacy.settled,
        vec![Settled {
            session: answered,
            request: request("fresh"),
            at_ms: now - 1_000,
        }]
    );
}

#[test]
fn a_reviewer_never_turned_on_stays_off() {
    let kept = read_legacy_from(&legacy_file(r#"{"enabled":false}"#), 0).unwrap();
    assert!(!kept.legacy.enabled);
    assert!(kept.agents.is_empty());
    assert_eq!(kept.reuse_minutes, None, "the default, not a choice");
    // A damaged record reads as off too.
    let kept = read_legacy_from(&legacy_file("not json"), 0).unwrap();
    assert!(!kept.legacy.enabled);
}

#[test]
fn a_file_that_is_not_the_reviewers_is_not_read() {
    let db = Connection::open_in_memory().unwrap();
    assert!(read_legacy_from(&db, 0).is_err());
}

/// The Permission reviewer's file on disk, private as it wrote it.
fn legacy_file_at(path: &Path, config: &str) {
    crate::secure_file::prepare_private_sqlite_file(path).unwrap();
    legacy_tables(
        Connection::open(crate::secure_file::sqlite_path(path)).unwrap(),
        config,
    );
}

/// The built-in Permission reviewer in the fixture host's registry, and
/// whether it is on.
fn seeded_reviewer(host: &SharedHost) -> Option<(uuid::Uuid, bool)> {
    let registry = agent_execution::registry(host).unwrap();
    let registry = registry.lock().unwrap();
    let id = registry.builtin_automation(PERMISSION_REVIEWER).unwrap()?;
    Some((id, registry.automation(id).unwrap().enabled))
}

fn reviewer_count(host: &SharedHost) -> usize {
    let registry = agent_execution::registry(host).unwrap();
    let registry = registry.lock().unwrap();
    registry
        .automations(None, 100)
        .unwrap()
        .iter()
        .filter(|summary| summary.name == "Permission reviewer")
        .count()
}

#[test]
fn a_reviewer_that_was_on_is_added_on_once_and_its_file_kept_for_a_downgrade() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::a_reviewer_that_was_on_is_added_on_once_and_its_file_kept_for_a_downgrade",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let legacy = path.with_file_name(LEGACY_FILE);
    legacy_file_at(
        &legacy,
        r#"{"enabled":true,"provider":"Codex","ttl_ms":1800000}"#,
    );

    assert!(seed_from(&host, Some(&legacy)));
    assert_eq!(
        seeded_reviewer(&host),
        Some((PERMISSION_REVIEWER_ID, true)),
        "on before, on after"
    );
    assert!(legacy.exists(), "an older release finds it as it left it");

    // Seeding again, even once the file says off, changes nothing.
    Connection::open(crate::secure_file::sqlite_path(&legacy))
        .unwrap()
        .execute(r#"UPDATE config SET record = '{"enabled":false}'"#, [])
        .unwrap();
    assert!(seed_from(&host, Some(&legacy)));
    assert_eq!(seeded_reviewer(&host), Some((PERMISSION_REVIEWER_ID, true)));
    assert_eq!(reviewer_count(&host), 1);

    // Turned off by the person, it stays off.
    {
        let registry = agent_execution::registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        let automation = registry.automation(PERMISSION_REVIEWER_ID).unwrap();
        registry
            .set_event_automation_enabled(automation.id, automation.revision, false, false, 1)
            .unwrap();
    }
    assert!(seed_from(&host, Some(&legacy)));
    assert_eq!(
        seeded_reviewer(&host),
        Some((PERMISSION_REVIEWER_ID, false))
    );
}

#[test]
fn a_reviewer_that_was_off_or_never_set_up_is_added_off() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::a_reviewer_that_was_off_or_never_set_up_is_added_off",
    )
    .is_some()
    {
        return;
    }
    // Never set up: no file at all.
    let (host, _, path) = fixture();
    let absent = path.with_file_name(LEGACY_FILE);
    assert!(seed_from(&host, Some(&absent)));
    assert_eq!(
        seeded_reviewer(&host),
        Some((PERMISSION_REVIEWER_ID, false))
    );
    assert!(seed_from(&host, Some(&absent)));
    assert_eq!(reviewer_count(&host), 1);
}

#[test]
fn the_reviewer_moves_to_an_open_project_when_its_own_closes() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    if isolated(
        "host::automations::builtins::tests::the_reviewer_moves_to_an_open_project_when_its_own_closes",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let legacy = path.with_file_name(LEGACY_FILE);
    legacy_file_at(
        &legacy,
        r#"{"enabled":true,"provider":"Codex","ttl_ms":1800000}"#,
    );
    assert!(seed_from(&host, Some(&legacy)));
    let registry = agent_execution::registry(&host).unwrap();
    let home = registry
        .lock()
        .unwrap()
        .automation(PERMISSION_REVIEWER_ID)
        .unwrap()
        .definition
        .agent
        .target
        .repository;
    let other = path.with_file_name("other");
    std::fs::create_dir_all(&other).unwrap();
    {
        let mut registry = registry.lock().unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: other.clone(),
                name: "Other".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
    }
    // Nothing to move while its project is open.
    assert!(service::move_stranded(&host).unwrap().moved.is_empty());
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::CloseProject { repository: home })
        .unwrap();
    let moves = service::move_stranded(&host).unwrap();
    assert!(moves.failed.is_empty());
    let moved = moves.moved;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, PERMISSION_REVIEWER_ID);
    let reviewer = registry
        .lock()
        .unwrap()
        .automation(PERMISSION_REVIEWER_ID)
        .unwrap();
    assert!(reviewer.enabled, "it keeps answering");
    assert_eq!(reviewer.revision, moved[0].to);
    assert_eq!(
        reviewer.definition.agent.target.directory,
        std::fs::canonicalize(&other).unwrap()
    );
    assert!(
        builtin::unedited(&reviewer.definition),
        "moving isn't an edit"
    );
    assert!(service::move_stranded(&host).unwrap().moved.is_empty());
}

#[test]
fn the_reviewers_reuse_time_carries_over_when_added_or_brought_up_to_date() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::the_reviewers_reuse_time_carries_over_when_added_or_brought_up_to_date",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let legacy = path.with_file_name(LEGACY_FILE);
    legacy_file_at(
        &legacy,
        r#"{"enabled":false,"provider":"Codex","ttl_ms":2700000}"#,
    );
    let reviewer = || {
        let (id, _) = seeded_reviewer(&host).unwrap();
        agent_execution::registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .automation(id)
            .unwrap()
    };
    // Added with the earlier reviewer's own reuse time.
    assert!(seed_from(&host, Some(&legacy)));
    assert_eq!(reviewer().definition.reuse_minutes, Some(45));

    // One added before built-ins had a reuse time takes it when brought up
    // to date: the earlier reviewer's, or else the default.
    for (file, minutes) in [
        (Some(legacy.as_path()), 45),
        (None, builtin::REVIEWER_REUSE_MINUTES),
    ] {
        let automation = reviewer();
        let mut first = builtin::default_at(
            PERMISSION_REVIEWER,
            1,
            automation.definition.agent.target.clone(),
        )
        .unwrap();
        first.agent.account = automation.definition.agent.account.clone();
        service::edit(&host, automation.id, automation.revision, first).unwrap();
        assert_eq!(reviewer().definition.reuse_minutes, None);
        assert!(seed_from(&host, file));
        let upgraded = reviewer().definition;
        assert_eq!(upgraded.builtin.unwrap().version, 2);
        assert_eq!(upgraded.reuse_minutes, Some(minutes));
    }
}

/// An update may have just handed the Permission reviewer's conversation to
/// this daemon. Closing it records that first, with the lineage the update's
/// census check needs, in the evidence the update reads; a conversation no
/// update handed over records nothing.
#[test]
fn a_reviewer_conversation_an_update_handed_over_is_recorded_as_closed_on_purpose() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    use crate::upgrade::handoff::{Chat, RecoveredChat, Store};
    if isolated(
        "host::automations::builtins::tests::a_reviewer_conversation_an_update_handed_over_is_recorded_as_closed_on_purpose",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    let serving = host.lock().unwrap().proof().clone();
    let mut previous = serving.clone();
    previous.host_incarnation = "previous".into();
    let source = chat::Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: crate::model::LaunchRecipe {
                program: "codex".into(),
                arguments: vec!["--sandbox".into(), "read-only".into()],
                working_directory: "/private/repo/.git".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: Some(previous),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let mut replacement = source.clone();
    replacement.proof = Some(serving.clone());
    let directory = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(Store::open(directory.path()).unwrap());
    store
        .record_recovered(&[RecoveredChat {
            evidence: Chat {
                source: source.clone(),
                launch: source.launch.clone(),
                previous_sources: vec![],
            },
            replacement,
            aliases: vec![],
        }])
        .unwrap();
    host.lock().unwrap().upgrade_evidence = Some(store.clone());

    // One no update handed over has nothing to record.
    crate::host::state::record_retired_upgrade_chat(
        &host,
        TerminalId::new(),
        Retirement::LegacyPermissionReviewer,
    )
    .unwrap();
    assert!(
        !store
            .recovered_chats()
            .unwrap()
            .proves_retired(&source, &serving)
    );

    let record = || {
        crate::host::state::record_retired_upgrade_chat(
            &host,
            source.id,
            Retirement::LegacyPermissionReviewer,
        )
        .unwrap()
    };
    // One that could not be closed after all has its record withdrawn.
    record();
    assert!(
        store
            .recovered_chats()
            .unwrap()
            .proves_retired(&source, &serving)
    );
    crate::host::state::forget_retired_upgrade_chat(&host, source.id);
    assert!(
        !store
            .recovered_chats()
            .unwrap()
            .proves_retired(&source, &serving)
    );

    record();
    // Closing forgets its recovered entry, as for any conversation.
    crate::host::state::retire_recovered_upgrade_chat(&host, source.id);
    let lineage = store.recovered_chats().unwrap();
    assert!(lineage.proves_retired(&source, &serving));
    let mut later = serving.clone();
    later.host_incarnation = "later".into();
    assert!(!lineage.proves_retired(&source, &later));
}
