use serde::de::DeserializeOwned;
use uuid::Uuid;

use super::super::tests::{fixture, test_identity};
use super::*;
use crate::{
    automations::{BotOptions, Firing, FiringState, Occurrence, Trigger, When},
    host::model::{Registry, automations::read_definition},
    model::TerminalId,
};

/// What 0.2.19 decodes, which knows these ways to start an automation alone.
/// As there, a record without one of them can't be read.
#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
enum When19 {
    Schedule(crate::automations::Schedule),
    PermissionPrompt { scope: Value },
    PullRequestMerged { scope: Value },
    CandidateSteward { scope: Value },
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct Definition19 {
    name: String,
    prompt: String,
    agent: crate::agent_execution::Spec,
    #[serde(flatten)]
    when: When19,
    session_mode: Value,
    precheck: Value,
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct Automation19 {
    id: Uuid,
    execution_revision: u64,
    definition: Definition19,
    enabled: bool,
    next: Option<Occurrence>,
    active_firing: Option<Uuid>,
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct Summary19 {
    id: Uuid,
    name: String,
    enabled: bool,
    next: Option<Occurrence>,
    active_firing: Option<Uuid>,
    #[serde(default)]
    event: Option<When19>,
}

const EXTERNAL: &str = "11111111-1111-4111-8111-111111111111";
const COMMAND: &str = "22222222-2222-4222-8222-222222222222";

/// An automation's record, as this release saves it.
fn record(id: &str, bot: &str, trigger: &str) -> String {
    format!(
        r#"{{"id":"{id}","revision":2,"execution_revision":2,"definition":{{"name":"Bot","prompt":"Answer","agent":{{"provider":"Claude","account":null,"target":{{"repository":"/data/bots/{id}","directory":"/data/bots/{id}","placement":null}},"surface":"Chat","model":null,"permission_mode":null,"reasoning_effort":null}},{trigger},"session_mode":"reuse","precheck":null,"visibility":"headfull"{bot}}},"target_identity":{{"device":1,"inode":1}},"enabled":true,"created_ms":100,"updated_ms":200,"next":null,"active_firing":null,"reuse_agent":null,"channel":null,"blocked":null}}"#
    )
}

fn insert(registry: &Registry, record: &str) -> Automation {
    let automation: Automation = decode(record).unwrap();
    assert_eq!(encode(&automation).unwrap(), record, "the literal is stale");
    let id = automation.id.to_string();
    registry
        .db
        .execute(
            "INSERT INTO automations(id,revision,record,summary,enabled,updated_ms,repository)
             VALUES(?1,2,?2,?3,1,200,?4)",
            params![
                id,
                record,
                encode(&automation.summary(None)).unwrap(),
                format!("/data/bots/{id}")
            ],
        )
        .unwrap();
    registry
        .db
        .execute(
            "INSERT INTO automation_revisions(automation,revision,definition,target_identity)
             VALUES(?1,2,?2,?3)",
            params![
                id,
                encode(&automation.definition).unwrap(),
                encode(&crate::host::automations::target::Identity::from(
                    test_identity()
                ))
                .unwrap()
            ],
        )
        .unwrap();
    automation
}

/// What `query` selects, each decoded as 0.2.19 does: one that can't be read
/// fails them all.
fn all<T: DeserializeOwned>(db: &rusqlite::Connection, query: &str) -> Vec<T> {
    db.prepare(query)
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|record| serde_json::from_str(&record.unwrap()).unwrap())
        .collect()
}

#[test]
fn an_older_daemon_goes_on_without_the_bots_it_cannot_read_and_they_come_back() {
    let (mut registry, directory, mut definition) = fixture();
    let due = Occurrence {
        due_ms: 1000,
        local: "2026-09-27T09:00".into(),
    };
    // A schedule with more triggers stays: that daemon doesn't look at them.
    definition.bot = BotOptions {
        pinned: true,
        project_agnostic: false,
        extra_triggers: vec![When::ShellCommand {
            command: "true".into(),
            interval_seconds: 30,
            timeout_seconds: 5,
        }],
        ..Default::default()
    };
    let scheduled = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let scheduled = registry
        .set_automation_enabled(scheduled.id, 1, Some(due), true, 200)
        .unwrap();
    insert(
        &registry,
        &record(
            EXTERNAL,
            r#","pinned":true,"project_agnostic":true"#,
            r#""external":{"label":"wacli-ai"}"#,
        ),
    );
    insert(
        &registry,
        &record(
            COMMAND,
            r#","project_agnostic":true,"extra_triggers":[{"external":{}}]"#,
            r#""shell_command":{"command":"echo '{\"a\":1}'","interval_seconds":60,"timeout_seconds":30}"#,
        ),
    );
    let ids = [scheduled.id, uuid(EXTERNAL), uuid(COMMAND)];
    let before = ids.map(|id| registry.automation(id).unwrap());
    let listed = registry.automations(None, 10).unwrap();
    assert_eq!(listed.len(), 3);
    let path = directory.path().join("model.sqlite3");
    drop(registry);

    Registry::downgrade_at(&path, 65).unwrap();
    let db = super::super::super::schema::open_readonly(&path).unwrap();
    // As 0.2.19 lists them, for one project too, and finds the ones due.
    for query in [
        "SELECT summary FROM automations WHERE deleted_ms IS NULL ORDER BY id LIMIT 100",
        "SELECT summary FROM automations WHERE deleted_ms IS NULL AND repository<>'' ORDER BY id",
    ] {
        let listed = all::<Summary19>(&db, query);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, scheduled.id);
    }
    let due = all::<Automation19>(
        &db,
        "SELECT record FROM automations WHERE deleted_ms IS NULL AND enabled=1
             AND next_due_ms<=5000 ORDER BY next_due_ms,id LIMIT 100",
    );
    assert_eq!(due.len(), 1);
    // It opens nothing that is removed, yet every record it might meet reads.
    assert_eq!(
        all::<Automation19>(&db, "SELECT record FROM automations").len(),
        3
    );
    all::<Summary19>(&db, "SELECT summary FROM automations");
    all::<Definition19>(&db, "SELECT definition FROM automation_revisions");
    // Its history lasts as long as that of one removed now.
    let removed: u64 = db
        .query_row(
            "SELECT min(deleted_ms) FROM automations WHERE deleted_ms IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(removed > 1_700_000_000_000, "{removed}");
    drop(db);

    let registry = Registry::at(&path).unwrap();
    assert_eq!(ids.map(|id| registry.automation(id).unwrap()), before);
    assert_eq!(registry.automations(None, 10).unwrap(), listed);
    for automation in &before {
        assert_eq!(
            read_definition(&registry.db, automation.id, automation.execution_revision).unwrap(),
            automation.definition
        );
    }
    let left: u32 = registry
        .db
        .query_row(
            "SELECT (SELECT count(*) FROM automations WHERE instr(record, 'set_aside'))
                 + (SELECT count(*) FROM automation_revisions WHERE instr(definition, 'set_aside'))",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

fn uuid(id: &str) -> Uuid {
    id.parse().unwrap()
}

/// A bot's run accepted, as `arrange` left it, before the store went back and
/// `meanwhile` happened to it there.
fn went_and_returned(
    arrange: impl FnOnce(&Registry, &Firing),
    meanwhile: impl FnOnce(&rusqlite::Connection),
) -> (Registry, tempfile::TempDir, Uuid, Firing) {
    let (mut registry, directory, mut definition) = fixture();
    definition.when = When::External { label: None };
    let bot = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    let bot = registry
        .set_event_automation_enabled(bot.id, 1, true, true, 150)
        .unwrap();
    let firing = registry
        .claim_automation(
            bot.id,
            bot.execution_revision,
            None,
            Trigger::Manual {
                request: Uuid::new_v4(),
            },
            None,
            true,
            Some("Hello"),
            200,
        )
        .unwrap()
        .firing;
    arrange(&registry, &firing);
    let path = directory.path().join("model.sqlite3");
    drop(registry);
    Registry::downgrade_at(&path, 65).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    // 0.2.19 looks for the runs under way in these.
    let running: u32 = db
        .query_row(
            "SELECT count(*) FROM automations WHERE active_firing IS NOT NULL
                 OR json_extract(record, '$.active_firing') IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(running, 0);
    meanwhile(&db);
    drop(db);
    let registry = Registry::at(&path).unwrap();
    let firing = registry.automation_run_detail(firing.id).unwrap().firing;
    (registry, directory, bot.id, firing)
}

#[test]
fn a_bots_run_that_was_never_sent_fails_and_leaves_the_bot_free() {
    let (registry, _directory, bot, firing) = went_and_returned(|_, _| {}, |_| {});
    assert_eq!(firing.state, FiringState::Failed);
    let bot = registry.automation(bot).unwrap();
    assert!(bot.enabled);
    assert_eq!((bot.active_firing, bot.blocked), (None, None));
}

/// Leaves `firing` in `state` without the run it had.
fn without_a_run(registry: &Registry, firing: &Firing, state: FiringState) {
    let mut firing = firing.clone();
    (firing.state, firing.agent, firing.run) = (state, None, None);
    let changed = registry
        .db
        .execute(
            "UPDATE automation_firings SET state=?2, record=?3, run_id=NULL WHERE id=?1",
            params![
                firing.id.to_string(),
                encode(&state).unwrap(),
                encode(&firing).unwrap()
            ],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_bots_run_that_waited_to_start_fails_rather_than_start_once_updated() {
    let (registry, _directory, bot, firing) = went_and_returned(
        |registry, firing| without_a_run(registry, firing, FiringState::Accepted),
        |_| {},
    );
    assert_eq!(firing.state, FiringState::Failed);
    assert!(firing.diagnostic.unwrap().contains("older version"));
    let bot = registry.automation(bot).unwrap();
    assert!(bot.enabled);
    assert_eq!((bot.active_firing, bot.blocked), (None, None));
    assert!(registry.active_automation_firings().unwrap().is_empty());
}

#[test]
fn a_bots_run_in_its_first_command_is_held_until_that_ends_and_never_starts() {
    let (mut registry, _directory, bot, firing) = went_and_returned(
        |registry, firing| without_a_run(registry, firing, FiringState::Prechecking),
        |_| {},
    );
    // Its command may still be at work, which the hold has the daemon look for.
    assert_eq!(firing.state, FiringState::Prechecking);
    assert_eq!(
        registry.automation(bot).unwrap().active_firing,
        Some(firing.id)
    );
    assert!(matches!(
        registry
            .recover_unlaunched_automation_precheck(firing.id, 400)
            .unwrap(),
        crate::host::model::automations::UnlaunchedPrecheck::Settled
    ));
    let ended = registry.automation_run_detail(firing.id).unwrap().firing;
    assert_eq!((ended.state, ended.run), (FiringState::Cancelled, None));
    assert_eq!(registry.automation(bot).unwrap().active_firing, None);
}

#[test]
fn a_bot_whose_project_closed_meanwhile_comes_back_off() {
    let (registry, _directory, bot, firing) = went_and_returned(
        |_, _| {},
        |db| {
            db.pragma_update(None, "foreign_keys", "OFF").unwrap();
            assert_eq!(db.execute("DELETE FROM projects", []).unwrap(), 1);
        },
    );
    let bot = registry.automation(bot).unwrap();
    assert!(!bot.enabled);
    assert_eq!((&bot.next, bot.channel), (&None, None));
    assert!(bot.execution_revision > firing.revision);
    assert_eq!(
        read_definition(&registry.db, bot.id, bot.execution_revision).unwrap(),
        bot.definition
    );
    let latest = &registry.automation_audit(bot.id, None, 1).unwrap().events[0];
    assert_eq!(
        latest.cause,
        crate::automations::LifecycleCause::ProjectClosed
    );
}

#[test]
fn the_command_of_a_bot_in_a_closed_project_does_not_run() {
    let (mut registry, _directory, mut definition) = fixture();
    definition.when = When::ShellCommand {
        command: "true".into(),
        interval_seconds: 30,
        timeout_seconds: 5,
    };
    let bot = registry
        .create_automation(definition, 100, test_identity())
        .unwrap();
    registry
        .set_event_automation_enabled(bot.id, 1, true, true, 150)
        .unwrap();
    let polled = |registry: &Registry| {
        registry
            .enabled_command_trigger_automations()
            .unwrap()
            .len()
    };
    assert_eq!(polled(&registry), 1);
    registry
        .db
        .execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM projects;")
        .unwrap();
    assert_eq!(polled(&registry), 0);
}

#[test]
fn a_bot_holds_the_run_it_had_under_way_again() {
    let (mut registry, _directory, bot, firing) = went_and_returned(
        |registry, firing| {
            registry
                .db
                .execute(
                    "INSERT INTO agent_dispatches(run, claimed_at) VALUES(?1, 1)",
                    [firing.run.unwrap().to_string()],
                )
                .unwrap();
        },
        // As it prunes the revisions of one removed long ago.
        |db| {
            db.pragma_update(None, "foreign_keys", "OFF").unwrap();
            db.execute("DELETE FROM automation_revisions", []).unwrap();
        },
    );
    assert_eq!(firing.state, FiringState::Accepted);
    let bot = registry.automation(bot).unwrap();
    assert!(bot.enabled);
    assert_eq!(bot.active_firing, Some(firing.id));
    assert_eq!(
        read_definition(&registry.db, bot.id, bot.execution_revision).unwrap(),
        bot.definition
    );
    // It is settled as after any restart.
    registry
        .reconcile_automation_run(firing.run.unwrap(), 400)
        .unwrap();
}

#[test]
fn a_request_for_a_bot_is_not_offered_as_a_schedule_and_is_offered_again() {
    let (mut registry, directory, mut definition) = fixture();
    definition.when = When::External { label: None };
    let repository = definition.agent.target.repository.clone();
    let proposal = registry
        .propose_automation(
            Uuid::new_v4(),
            crate::agent_execution::Origin::Child {
                parent: crate::agent_execution::Lineage(TerminalId::new()),
            },
            definition.clone(),
            definition,
            test_identity(),
            None,
            100,
        )
        .unwrap();
    let path = directory.path().join("model.sqlite3");
    drop(registry);
    Registry::downgrade_at(&path, 65).unwrap();
    let db = super::super::super::schema::open_readonly(&path).unwrap();
    let pending: u32 = db
        .query_row(
            "SELECT count(*) FROM automation_proposals WHERE pending=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    drop(db);
    let registry = Registry::at(&path).unwrap();
    let offered = registry
        .pending_automation_proposals(&repository, None, 10)
        .unwrap();
    assert_eq!(offered.len(), 1);
    assert_eq!(
        registry.automation_proposal(proposal.id, None).unwrap(),
        Some(proposal)
    );
}

/// 0.2.19 rewrote this bot's record, as it does once the bot comes due, which
/// leaves out what it doesn't know. The revision it is at still says.
#[test]
fn a_bot_that_0_2_19_wrote_belongs_to_no_project_and_has_its_triggers_again() {
    let (registry, directory, _) = fixture();
    let bot = insert(
        &registry,
        &record(
            EXTERNAL,
            r#","pinned":true,"project_agnostic":true,"extra_triggers":[{"external":{}}]"#,
            r#""schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"}"#,
        ),
    );
    let path = directory.path().join("model.sqlite3");
    drop(registry);
    Registry::downgrade_at(&path, 65).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "UPDATE automations SET enabled = 0,
             record = json_remove(json_set(record, '$.enabled', json('false')),
                 '$.definition.pinned', '$.definition.project_agnostic',
                 '$.definition.extra_triggers'),
             summary = json_remove(json_set(summary, '$.enabled', json('false')), '$.pinned',
                 '$.trigger_label', '$.project_agnostic', '$.trigger_count');",
    )
    .unwrap();
    drop(db);

    let registry = Registry::at(&path).unwrap();
    let mut expected = bot;
    expected.enabled = false;
    // Pinning it made no revision, so what that says may be out of date.
    expected.definition.bot.pinned = false;
    assert_eq!(registry.automation(expected.id).unwrap(), expected);
    assert_eq!(
        registry.automations(None, 10).unwrap(),
        [expected.summary(None)]
    );
}

/// 0.2.22 turned this bot off: its record keeps what it doesn't know, and its
/// summary and the revision it made don't.
#[test]
fn a_bot_that_0_2_22_wrote_is_listed_and_run_as_what_it_is() {
    let (registry, directory, _) = fixture();
    let bot = insert(
        &registry,
        &record(
            EXTERNAL,
            r#","pinned":true,"project_agnostic":true,"extra_triggers":[{"external":{}}]"#,
            r#""schedule":{"pattern":{"daily":{"hour":9,"minute":0}},"timezone":"UTC"}"#,
        ),
    );
    let listed = registry.automations(None, 10).unwrap();
    registry
        .db
        .execute_batch(
            "UPDATE automations SET summary = json_remove(summary, '$.pinned', '$.trigger_label',
                 '$.project_agnostic', '$.trigger_count', '$.channel', '$.reuse_agent');
             UPDATE automation_revisions SET definition = json_remove(definition, '$.pinned',
                 '$.project_agnostic', '$.extra_triggers');
             UPDATE last_opened SET build = '0.2.22';",
        )
        .unwrap();
    assert!(!registry.automations(None, 10).unwrap()[0].pinned);
    let path = directory.path().join("model.sqlite3");
    drop(registry);

    let registry = Registry::at(&path).unwrap();
    assert_eq!(registry.automations(None, 10).unwrap(), listed);
    let runs = read_definition(&registry.db, bot.id, bot.execution_revision).unwrap();
    assert!(runs.is_project_agnostic());
    assert_eq!(runs.bot.extra_triggers, bot.definition.bot.extra_triggers);
    assert_eq!(registry.automation(bot.id).unwrap(), bot);
    // Once put right, there is nothing to write.
    drop(registry);
    let mut db = rusqlite::Connection::open(&path).unwrap();
    let tx = db.transaction().unwrap();
    resume(&tx).unwrap();
    assert_eq!(tx.total_changes(), 0);
}
