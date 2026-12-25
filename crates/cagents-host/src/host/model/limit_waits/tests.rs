use super::*;
use crate::{
    account::Account,
    agent::Provider,
    model::{LaunchRecipe, TerminalId},
};

const HOUR: u64 = 3_600_000;

fn registry() -> (Registry, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    (registry, directory)
}

fn stopped(stopped_ms: u64) -> LimitWait {
    let session = Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: Some("conversation".into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
    };
    LimitWait::new(
        Lineage(session.id),
        session,
        None,
        stopped_ms,
        None,
        KeptSettings {
            model: Some("opus".into()),
            reasoning: None,
            permission_mode: Some("plan".into()),
        },
        None,
    )
}

fn until(until_ms: Option<u64>) -> Option<WaitsFor> {
    Some(WaitsFor {
        own: false,
        account: None,
        until_ms,
        seen_ms: HOUR,
        closed: Vec::new(),
    })
}

/// Of two that read a wait, only the first to change it does.
#[test]
fn a_wait_changes_only_as_it_was_last_read() {
    let (mut registry, _directory) = registry();
    let mut daemon = registry.follow_limit_stop(stopped(HOUR)).unwrap();
    let mut person = registry.limit_wait(daemon.lineage).unwrap().unwrap();
    assert_eq!(person, daemon);

    person.phase = WaitPhase::Ended;
    assert!(registry.change_limit_wait(&mut person).unwrap());
    daemon.phase = WaitPhase::Asking;
    assert!(!registry.change_limit_wait(&mut daemon).unwrap());
    assert!(!registry.forget_limit_wait(&daemon).unwrap());
    let saved = registry.limit_wait(daemon.lineage).unwrap().unwrap();
    assert_eq!(saved, person);
    assert_eq!(saved.kept.permission_mode.as_deref(), Some("plan"));

    // A stop that comes later takes its place, whoever read the last one.
    let mut again = saved.clone();
    again.stopped_ms = 2 * HOUR;
    again.phase = WaitPhase::Waiting;
    let again = registry.follow_limit_stop(again).unwrap();
    assert!(!registry.forget_limit_wait(&saved).unwrap());
    assert!(registry.forget_limit_wait(&again).unwrap());
    assert_eq!(registry.limit_waits().unwrap(), []);
}

/// What is about to go on comes first, then what goes on first.
#[test]
fn waits_are_listed_in_the_order_they_go_on() {
    let (mut registry, _directory) = registry();
    let mut lineages = Vec::new();
    for waits_for in [until(Some(5 * HOUR)), None, until(Some(2 * HOUR))] {
        let mut wait = stopped(HOUR);
        wait.waits_for = waits_for;
        lineages.push(registry.follow_limit_stop(wait).unwrap().lineage);
    }
    let listed: Vec<_> = registry
        .limit_waits()
        .unwrap()
        .into_iter()
        .map(|wait| wait.lineage)
        .collect();
    assert_eq!(listed, [lineages[1], lineages[2], lineages[0]]);
}

/// One row a daemon can't read doesn't keep the others from going on.
#[test]
fn an_unreadable_wait_hides_no_other() {
    let (mut registry, _directory) = registry();
    let wait = registry.follow_limit_stop(stopped(HOUR)).unwrap();
    registry
        .db
        .execute(
            "INSERT INTO chat_limit_waits(lineage, revision, record) VALUES ('other', 1, '{}')",
            [],
        )
        .unwrap();
    assert_eq!(registry.limit_waits().unwrap(), [wait]);
}

/// Nor does a later stop take its place, as it can say more than this daemon
/// knows of.
#[test]
fn an_unreadable_wait_is_not_replaced() {
    let (mut registry, _directory) = registry();
    let wait = registry.follow_limit_stop(stopped(HOUR)).unwrap();
    let saved = |registry: &Registry| -> (u64, String) {
        registry
            .db
            .query_row("SELECT revision, record FROM chat_limit_waits", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap()
    };
    registry
        .db
        .execute(
            "UPDATE chat_limit_waits SET record = json_set(record, '$.phase', 'Later')",
            [],
        )
        .unwrap();
    let before = saved(&registry);
    assert!(registry.follow_limit_stop(wait).is_err());
    assert_eq!(saved(&registry), before);
}

#[test]
fn owed_modes_are_replaced_as_a_whole() {
    let (mut registry, _directory) = registry();
    let modes = |modes: &[(&str, &str)]| -> BTreeMap<String, String> {
        modes
            .iter()
            .map(|(conversation, mode)| ((*conversation).into(), (*mode).into()))
            .collect()
    };
    for owed in [
        modes(&[("first", "plan"), ("second", "default")]),
        modes(&[("second", "plan")]),
        modes(&[]),
    ] {
        registry.save_owed_modes(&owed).unwrap();
        assert_eq!(registry.owed_modes().unwrap(), owed);
    }
}

/// An account a conversation left is one of those only until it is back, and
/// only for that conversation.
#[test]
fn an_account_left_is_forgotten_once_it_is_back() {
    let (mut registry, _directory) = registry();
    let account = Account::system(Provider::Claude).id();
    let (lineage, other) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
    registry
        .leave_account(lineage, &account, 2 * HOUR, HOUR)
        .unwrap();
    let left = |registry: &Registry, lineage, now| registry.accounts_left(lineage, now).unwrap();
    assert_eq!(left(&registry, lineage, HOUR), BTreeSet::from([account]));
    assert_eq!(left(&registry, other, HOUR), BTreeSet::new());
    assert_eq!(left(&registry, lineage, 2 * HOUR), BTreeSet::new());
}
