use super::*;

fn codex() -> Result<Option<Provider>, String> {
    Ok(Some(Provider::Codex))
}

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
        subject: None,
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
            request_id: "fresh".into(),
            request: SettledRequest::Whole(Box::new(request("fresh"))),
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

/// The built-in may do more than the reviewer before it could, so one that isn't
/// as it came is left for the person to turn on.
#[test]
fn only_a_reviewer_as_it_came_is_carried_over_on() {
    for (config, on) in [
        (
            r#"{"enabled":true,"provider":"Codex","ttl_ms":1800000}"#,
            true,
        ),
        (
            r#"{"enabled":true,"provider":"Codex","ttl_ms":60000}"#,
            true,
        ),
        (
            r#"{"enabled":true,"provider":"Claude","ttl_ms":1800000}"#,
            false,
        ),
        (r#"{"enabled":true,"ttl_ms":1800000}"#, false),
    ] {
        let kept = read_legacy_from(&legacy_file(config), 0).unwrap();
        assert_eq!(kept.legacy.enabled, on, "{config}");
    }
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

    assert!(seed_from(&host, Some(&legacy), &codex));
    assert_eq!(
        seeded_reviewer(&host),
        Some((PERMISSION_REVIEWER_ID, true)),
        "on before, on after"
    );
    // It had nothing else a person could change but its reuse time.
    let mut taken = reviewer(&host).definition;
    taken.agent.account = None;
    let target = taken.agent.target.clone();
    let latest = builtin::default(PERMISSION_REVIEWER, target).unwrap();
    assert_eq!(taken.prompt, latest.prompt);
    assert_eq!(taken.agent, latest.agent, "with full access");
    assert!(legacy.exists(), "an older release finds it as it left it");

    // Seeding again, even once the file says off, changes nothing.
    Connection::open(crate::secure_file::sqlite_path(&legacy))
        .unwrap()
        .execute(r#"UPDATE config SET record = '{"enabled":false}'"#, [])
        .unwrap();
    assert!(seed_from(&host, Some(&legacy), &codex));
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
    assert!(seed_from(&host, Some(&legacy), &codex));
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
    assert!(seed_from(&host, Some(&absent), &codex));
    assert_eq!(
        seeded_reviewer(&host),
        Some((PERMISSION_REVIEWER_ID, false))
    );
    assert!(seed_from(&host, Some(&absent), &codex));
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
    assert!(seed_from(&host, Some(&legacy), &codex));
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
    // The PR merger, taking the queue for every project too, moves with it.
    let moved = moves.moved;
    assert_eq!(moved.len(), 2);
    let moved = moved
        .iter()
        .find(|moved| moved.id == PERMISSION_REVIEWER_ID)
        .unwrap();
    let reviewer = registry
        .lock()
        .unwrap()
        .automation(PERMISSION_REVIEWER_ID)
        .unwrap();
    assert!(reviewer.enabled, "it keeps answering");
    assert_eq!(reviewer.revision, moved.to);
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
    assert!(seed_from(&host, Some(&legacy), &codex));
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
        assert!(seed_from(&host, file, &codex));
        let upgraded = reviewer().definition;
        assert_eq!(
            upgraded.builtin.unwrap().version,
            builtin::latest(PERMISSION_REVIEWER).unwrap()
        );
        assert_eq!(upgraded.reuse_minutes, Some(minutes));
    }
}

/// The Permission reviewer of cagents 0.2.24 in `host`, its second version, on
/// as it came.
fn reviewer_at(host: &SharedHost, version: u32) -> crate::automations::Automation {
    let registry = agent_execution::registry(host).unwrap();
    let project = registry.lock().unwrap().projects().unwrap().remove(0);
    let target = service::project_target(project.repository);
    let earlier = builtin::default_at(PERMISSION_REVIEWER, version, target).unwrap();
    let (definition, identity) = service::prepare_builtin(host, earlier, None).unwrap();
    let on = Legacy {
        enabled: true,
        ..Default::default()
    };
    registry
        .lock()
        .unwrap()
        .add_builtin(PERMISSION_REVIEWER_ID, definition, identity, on, 1)
        .unwrap()
}

/// Saves the reviewer in `host` as `change` has it, and turns it on again.
fn changed_by_the_person(
    host: &SharedHost,
    change: impl FnOnce(&mut crate::automations::Definition),
) -> crate::automations::Automation {
    let before = reviewer(host);
    let mut definition = before.definition;
    change(&mut definition);
    service::edit(host, before.id, before.revision, definition).unwrap();
    let edited = reviewer(host);
    assert!(!edited.enabled);
    let registry = agent_execution::registry(host).unwrap();
    let mut registry = registry.lock().unwrap();
    registry
        .set_event_automation_enabled(edited.id, edited.revision, true, true, 2)
        .unwrap()
}

/// From the third version on it has full access. An earlier one whose triggers the person changed
/// isn't given that, nor turned off: it goes on as it was, by the rules it had.
#[test]
fn an_update_leaves_a_reviewer_with_changed_triggers_on_and_only_reading() {
    use crate::{
        automations::{
            PromptScope, When,
            prompts::{FORMER_RULES, FORMER_RULES_KEY, FORMER_TASK_RULES, FORMER_TASK_RULES_KEY},
        },
        host::agent_execution::tests::{fixture, isolated},
    };
    if isolated(
        "host::automations::builtins::tests::an_update_leaves_a_reviewer_with_changed_triggers_on_and_only_reading",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    reviewer_at(&host, 2);
    let before = changed_by_the_person(&host, |definition| {
        let scope = PromptScope::Project;
        definition
            .edit_trigger(1, When::PermissionPrompt { scope })
            .unwrap();
    });
    // Whatever kept the rules from it, it isn't brought up to date instead.
    let database = Connection::open(crate::secure_file::sqlite_path(&path)).unwrap();
    for key in [FORMER_RULES_KEY, FORMER_TASK_RULES_KEY] {
        database
            .execute(
                "INSERT INTO automation_builtins_added(key, added_ms) VALUES (?1, 1)",
                [key],
            )
            .unwrap();
    }
    assert!(seed_from(&host, None, &codex));
    assert_eq!(reviewer(&host), before);

    database
        .execute(
            "DELETE FROM automation_builtins_added WHERE key IN (?1, ?2)",
            [FORMER_RULES_KEY, FORMER_TASK_RULES_KEY],
        )
        .unwrap();
    assert!(seed_from(&host, None, &codex));
    let after = reviewer(&host);
    assert!(after.enabled);
    let mut expected = before.definition;
    expected.prompt = format!(
        "{}\n\n{FORMER_RULES}\n\n{FORMER_TASK_RULES}",
        expected.prompt.trim_end()
    );
    assert_eq!(after.definition, expected, "nothing else of it changed");
    assert_eq!(
        after.definition.agent.permission_mode.as_deref(),
        Some("never/read-only")
    );
    assert!(seed_from(&host, None, &codex));
    assert_eq!(reviewer(&host), after);
}

/// The third version had full access already, so one with another trigger takes
/// the latest's instructions, with nothing added to them, and stays on.
#[test]
fn an_update_keeps_a_third_reviewer_with_an_added_trigger_on() {
    use crate::{
        automations::When,
        host::agent_execution::tests::{fixture, isolated},
    };
    if isolated(
        "host::automations::builtins::tests::an_update_keeps_a_third_reviewer_with_an_added_trigger_on",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    reviewer_at(&host, 3);
    let before = changed_by_the_person(&host, |definition| {
        definition
            .add_trigger(When::External { label: None })
            .unwrap();
    });
    assert!(seed_from(&host, None, &codex));
    let after = reviewer(&host);
    assert!(after.enabled);
    let target = before.definition.agent.target.clone();
    let mut expected = builtin::default(PERMISSION_REVIEWER, target).unwrap();
    expected.agent.account = before.definition.agent.account.clone();
    expected.bot = before.definition.bot.clone();
    assert_eq!(after.definition, expected);
    assert_eq!(
        after.definition.agent.permission_mode,
        before.definition.agent.permission_mode
    );
    assert!(seed_from(&host, None, &codex));
    assert_eq!(reviewer(&host), after);
}

/// A trigger added and removed again leaves the reviewer as it came.
#[test]
fn an_update_leaves_a_reviewer_on_whose_added_trigger_was_removed() {
    use crate::{
        automations::When,
        host::agent_execution::tests::{fixture, isolated},
    };
    if isolated(
        "host::automations::builtins::tests::an_update_leaves_a_reviewer_on_whose_added_trigger_was_removed",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    reviewer_at(&host, 2);
    let mut added = None;
    changed_by_the_person(&host, |definition| {
        added = Some(
            definition
                .add_trigger(When::External { label: None })
                .unwrap(),
        );
    });
    let before = changed_by_the_person(&host, |definition| {
        definition.remove_trigger(added.unwrap()).unwrap();
    });
    assert_ne!(before.definition.bot, Default::default(), "its ID is taken");
    assert!(seed_from(&host, None, &codex));
    let after = reviewer(&host);
    assert!(after.enabled);
    assert_eq!(after.definition.builtin.as_ref().unwrap().version, 5);
    assert_eq!(after.definition.bot, before.definition.bot);
    assert!(builtin::unedited(&after.definition));
}

/// The fixture host with only a `--separate-git-dir` project open, whose
/// checkout nothing names, and its built-ins added at the key: that key, and
/// the checkout.
fn seeded_at_a_git_directory() -> (SharedHost, PathBuf, PathBuf) {
    use crate::{model::ProjectKind, workspace_model::ModelEdit};
    let (host, _, path) = crate::host::agent_execution::tests::fixture();
    let root = path.parent().unwrap().canonicalize().unwrap();
    git(
        &root,
        &["init", "--template=", "--separate-git-dir", "kept", "work"],
    );
    let (key, checkout) = (root.join("kept"), root.join("work"));
    {
        let registry = agent_execution::registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        for project in registry.projects().unwrap() {
            registry
                .apply(&ModelEdit::CloseProject {
                    repository: project.repository,
                })
                .unwrap();
        }
        registry
            .apply(&ModelEdit::OpenProject {
                repository: key.clone(),
                name: "work".into(),
                kind: ProjectKind::Git,
            })
            .unwrap();
    }
    assert!(seed_from(&host, None, &codex));
    (host, key, checkout)
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(directory)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn reviewer(host: &SharedHost) -> crate::automations::Automation {
    let (id, _) = seeded_reviewer(host).unwrap();
    agent_execution::registry(host)
        .unwrap()
        .lock()
        .unwrap()
        .automation(id)
        .unwrap()
}

/// Moving an automation pauses it for new consent, so one saved at a Git
/// directory moves only when the person chooses another place.
#[test]
fn an_edit_of_something_else_keeps_an_automation_at_a_git_directory() {
    if crate::host::agent_execution::tests::isolated(
        "host::automations::builtins::tests::an_edit_of_something_else_keeps_an_automation_at_a_git_directory",
    )
    .is_some()
    {
        return;
    }
    let (host, key, checkout) = seeded_at_a_git_directory();
    let added = reviewer(&host);
    let target = added.definition.agent.target.clone();
    assert_eq!(target.directory, key);
    // From here on, the checkout can be found.
    git(&checkout, &["config", "core.worktree", "../work"]);

    // Brought up to date from an earlier release's default, while on.
    let first = builtin::default_at(PERMISSION_REVIEWER, 1, target.clone()).unwrap();
    let first = service::edit(&host, added.id, added.revision, first).unwrap();
    assert_eq!(first.definition.builtin.unwrap().version, 1);
    agent_execution::registry(&host)
        .unwrap()
        .lock()
        .unwrap()
        .set_event_automation_enabled(added.id, first.revision, true, true, 1)
        .unwrap();
    assert!(seed_from(&host, None, &codex));
    let upgraded = reviewer(&host);
    assert_eq!(
        upgraded.definition.builtin.as_ref().unwrap().version,
        builtin::latest(PERMISSION_REVIEWER).unwrap()
    );
    assert!(upgraded.enabled);
    assert_eq!(upgraded.definition.agent.target, target);

    let mut definition = upgraded.definition;
    definition.name = "Answers prompts".into();
    let renamed = service::edit(&host, added.id, upgraded.revision, definition).unwrap();
    assert_eq!(renamed.definition.name, "Answers prompts");
    assert!(renamed.enabled);
    assert_eq!(renamed.definition.agent.target, target);

    // Choosing the main checkout moves it, for the person to enable again.
    let mut definition = renamed.definition;
    definition.agent.target.directory = checkout.clone();
    let moved = service::edit(&host, added.id, renamed.revision, definition).unwrap();
    assert_eq!(moved.definition.agent.target.directory, checkout);
    assert!(!moved.enabled);
}

#[test]
fn a_built_in_added_at_a_git_directory_is_not_enabled_without_its_checkout() {
    if crate::host::agent_execution::tests::isolated(
        "host::automations::builtins::tests::a_built_in_added_at_a_git_directory_is_not_enabled_without_its_checkout",
    )
    .is_some()
    {
        return;
    }
    let (host, key, _) = seeded_at_a_git_directory();
    let added = reviewer(&host);
    assert_eq!(added.definition.agent.target.directory, key);
    assert!(!added.enabled);
    assert_eq!(
        service::enabled(&host, added.id, added.revision, true, true, None).unwrap_err(),
        crate::project_location::NO_MAIN_CHECKOUT
    );
    assert!(!reviewer(&host).enabled);
}

#[test]
fn an_automation_saved_at_a_git_directory_is_enabled_only_once_moved_to_the_checkout() {
    if crate::host::agent_execution::tests::isolated(
        "host::automations::builtins::tests::an_automation_saved_at_a_git_directory_is_enabled_only_once_moved_to_the_checkout",
    )
    .is_some()
    {
        return;
    }
    let (host, key, checkout) = seeded_at_a_git_directory();
    // As a submodule's Git directory names its checkout.
    git(&checkout, &["config", "core.worktree", "../work"]);
    let added = reviewer(&host);
    assert_eq!(added.definition.agent.target.directory, key);
    let refusal = service::enabled(&host, added.id, added.revision, true, true, None).unwrap_err();
    assert!(
        refusal.contains(&checkout.display().to_string()),
        "{refusal}"
    );
    assert!(!reviewer(&host).enabled);

    let mut definition = added.definition;
    definition.agent.target.directory = checkout;
    let moved = service::edit(&host, added.id, added.revision, definition).unwrap();
    // Only the person's consent is missing now.
    assert_eq!(
        service::enabled(&host, moved.id, moved.revision, true, false, None).unwrap_err(),
        crate::automations::CONFIRM_ENABLING
    );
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
    host.set_upgrade_evidence(Some(store.clone()));

    use crate::host::state::DeliberateClose;
    let proven = || {
        store
            .recovered_chats()
            .unwrap()
            .proves_retired(&source, &serving)
    };
    // One no update handed over has nothing to record.
    drop(
        DeliberateClose::record(
            &host,
            TerminalId::new(),
            CloseReason::LegacyPermissionReviewer,
        )
        .unwrap(),
    );
    assert!(!proven());

    // The record stands once the conversation is no longer listed, as this
    // one, which the fixture never started, is not.
    drop(DeliberateClose::record(&host, source.id, CloseReason::LegacyPermissionReviewer).unwrap());
    assert!(proven());
    // Closing forgets its recovered entry, as for any conversation.
    crate::host::state::retire_recovered_upgrade_chat(&host, source.id);
    let lineage = store.recovered_chats().unwrap();
    assert!(lineage.proves_retired(&source, &serving));
    let mut later = serving.clone();
    later.host_incarnation = "later".into();
    assert!(!lineage.proves_retired(&source, &later));
}

/// The built-in `key` of `host`, if it has one that isn't removed.
fn built_in(host: &SharedHost, key: &str) -> Option<crate::automations::Automation> {
    let registry = agent_execution::registry(host).unwrap();
    let registry = registry.lock().unwrap();
    let id = registry.builtin_automation(key).unwrap()?;
    Some(registry.automation(id).unwrap())
}

/// Adds the Merged worktree check to `host` as a release that offered it did,
/// changed by `change`.
fn add_check(
    host: &SharedHost,
    change: impl FnOnce(&mut crate::automations::Definition),
) -> crate::automations::Automation {
    let registry = agent_execution::registry(host).unwrap();
    let project = registry.lock().unwrap().projects().unwrap().remove(0);
    let target = service::project_target(project.repository);
    let mut check = builtin::default(builtin::MERGED_WORKTREES, target).unwrap();
    change(&mut check);
    let (check, identity) = service::prepare_builtin(host, check, None).unwrap();
    registry
        .lock()
        .unwrap()
        .add_builtin(uuid::Uuid::new_v4(), check, identity, Default::default(), 1)
        .unwrap()
}

#[test]
fn a_new_install_has_the_pr_merger_off_and_no_merged_worktree_check() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::a_new_install_has_the_pr_merger_off_and_no_merged_worktree_check",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    assert!(seed_from(&host, None, &codex));
    assert_eq!(built_in(&host, builtin::MERGED_WORKTREES), None);
    let merger = built_in(&host, builtin::PR_MERGER).unwrap();
    assert!(!merger.enabled);
    assert!(builtin::untouched(&merger.definition));
    let registry = agent_execution::registry(&host).unwrap();
    // A release that has the check adds it only where it never was.
    assert!(
        registry
            .lock()
            .unwrap()
            .builtin_added(builtin::MERGED_WORKTREES)
            .unwrap()
    );

    // Once on, it takes the queue.
    let on = registry
        .lock()
        .unwrap()
        .set_event_automation_enabled(merger.id, merger.revision, true, true, 2)
        .unwrap();
    assert!(on.enabled);
    let stewards = registry.lock().unwrap().stewards().unwrap();
    assert_eq!(stewards.len(), 1);
    assert_eq!(stewards[0].id, merger.id);
    assert!(stewards[0].has_room);

    // One removed stays removed.
    service::remove(&host, merger.id, on.revision).unwrap();
    assert!(seed_from(&host, None, &codex));
    assert_eq!(built_in(&host, builtin::PR_MERGER), None);
}

/// What one is added on follows what the person has. Once it is added it is
/// theirs, whatever they install later.
#[test]
fn a_built_in_is_added_on_the_provider_the_person_has_and_stays_there() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::a_built_in_is_added_on_the_provider_the_person_has_and_stays_there",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    let added = || {
        builtin::KEYS
            .iter()
            .map(|key| built_in(&host, key).unwrap())
    };
    // Not before it is known what they have.
    assert!(!seed_from(&host, None, &|| Ok(None)));
    assert!(!seed_from(&host, None, &|| Err("unreadable".into())));
    assert_eq!(built_in(&host, builtin::PR_MERGER), None);
    assert!(seed_from(&host, None, &|| Ok(Some(Provider::Claude))));
    let first: Vec<_> = added().collect();
    for bot in &first {
        assert_eq!(bot.definition.agent.provider, Provider::Claude);
        assert!(!bot.enabled && builtin::untouched(&bot.definition));
    }
    assert!(seed_from(&host, None, &codex));
    assert!(added().eq(first));
}

#[test]
fn an_unused_merged_worktree_check_is_removed_once() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::an_unused_merged_worktree_check_is_removed_once",
    )
    .is_some()
    {
        return;
    }
    let (host, _, _) = fixture();
    let check = add_check(&host, |_| {});
    assert!(seed_from(&host, None, &codex));
    assert_eq!(built_in(&host, builtin::MERGED_WORKTREES), None);
    let registry = agent_execution::registry(&host).unwrap();
    assert!(registry.lock().unwrap().automation(check.id).is_err());

    // One the person adds after that, as a window from before still can, stays.
    let mut definition = check.definition;
    definition.settle_triggers(None);
    let again = service::create(&host, definition).unwrap();
    assert!(seed_from(&host, None, &codex));
    assert_eq!(built_in(&host, builtin::MERGED_WORKTREES), Some(again));
}

#[test]
fn a_merged_worktree_check_someone_made_their_own_stays() {
    use crate::host::agent_execution::tests::{fixture, isolated};
    if isolated(
        "host::automations::builtins::tests::a_merged_worktree_check_someone_made_their_own_stays",
    )
    .is_some()
    {
        return;
    }
    let (host, _, path) = fixture();
    let database = Connection::open(crate::secure_file::sqlite_path(&path)).unwrap();
    let stays = || {
        let before = built_in(&host, builtin::MERGED_WORKTREES).unwrap();
        // Also at a later start.
        for _ in 0..2 {
            assert!(seed_from(&host, None, &codex));
            let after = built_in(&host, builtin::MERGED_WORKTREES);
            assert_eq!(after.as_ref(), Some(&before));
        }
        before
    };
    let turned = |check: &crate::automations::Automation, on: bool| {
        let registry = agent_execution::registry(&host).unwrap();
        let mut registry = registry.lock().unwrap();
        registry
            .set_event_automation_enabled(check.id, check.revision, on, on, 2)
            .unwrap()
    };
    // Makes `host` one that was not updated yet again.
    let start_over = |check: crate::automations::Automation| {
        service::remove(&host, check.id, check.revision).unwrap();
        let forgotten = database
            .execute(
                "DELETE FROM automation_builtins_added WHERE key = ?1",
                [builtin::retirement(builtin::MERGED_WORKTREES)],
            )
            .unwrap();
        assert_eq!(forgotten, 1);
    };

    add_check(&host, |check| check.prompt.push_str(" Be brief."));
    start_over(stays());

    add_check(&host, |check| check.bot.pinned = true);
    start_over(stays());

    turned(&add_check(&host, |_| {}), true);
    let check = stays();
    assert!(check.enabled);
    // Turned off after the update, it stays too.
    turned(&check, false);
    start_over(stays());

    // Off and as it came, but it told of a merge once. That run may be gone
    // from its history by now.
    let check = add_check(&host, |_| {});
    database
        .execute(
            "INSERT INTO automation_merge_starts(automation, occurrence) VALUES (?1, 'app#7')",
            [check.id.to_string()],
        )
        .unwrap();
    start_over(stays());

    // On until cagents turned it off, as when its project closed.
    let on = turned(&add_check(&host, |_| {}), true);
    database
        .execute(
            "UPDATE automations SET enabled = 0, next_due_ms = NULL,
                 record = json_set(record, '$.enabled', json('false'), '$.next', NULL)
             WHERE id = ?1",
            [on.id.to_string()],
        )
        .unwrap();
    start_over(stays());

    // The person tried it without a merge, and turned it off again.
    let on = turned(&add_check(&host, |_| {}), true);
    turned(&on, false);
    assert!(seed_from(&host, None, &codex));
    assert_eq!(built_in(&host, builtin::MERGED_WORKTREES), None);
}
