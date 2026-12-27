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

/// What a move is still to say is kept with the wait. An earlier daemon wrote
/// rows without it, and one of its own reads those as nothing to say.
#[test]
fn a_wait_keeps_what_its_move_is_to_say() {
    let (mut registry, _directory) = registry();
    let work = Account::system(Provider::Claude).id();
    let elsewhere = Account::system(Provider::Codex).id();
    let mut wait = stopped(HOUR);
    wait.unsaid = Some(Unsaid {
        account: work.clone(),
        moved: Moved {
            to: Some("Work".into()),
            from: None,
            left: Cause::Usage,
            back_ms: Some(2 * HOUR),
            archived: false,
        },
        why: "Continue.".into(),
        ended: 1,
    });
    let wait = registry.follow_limit_stop(wait).unwrap();
    let saved = registry.limit_wait(wait.lineage).unwrap().unwrap();
    assert_eq!(saved, wait);
    assert_eq!(saved.unsaid_on(Some(&work)), wait.unsaid.as_ref());
    assert_eq!(saved.unsaid_on(Some(&elsewhere)), None);
    assert_eq!(saved.unsaid_on(None), None);

    // Fields it has gained since count as "no" where they are missing.
    let mut earlier = serde_json::to_value(&wait).unwrap();
    assert!(
        earlier
            .as_object_mut()
            .unwrap()
            .remove("project_chose")
            .is_some()
    );
    let moved = earlier["unsaid"]["moved"].as_object_mut().unwrap();
    assert!(moved.remove("archived").is_some());
    let earlier: LimitWait = serde_json::from_value(earlier).unwrap();
    assert!(!earlier.project_chose);
    assert_eq!(earlier.unsaid, wait.unsaid);

    let mut earlier = serde_json::to_value(&wait).unwrap();
    assert!(earlier.as_object_mut().unwrap().remove("unsaid").is_some());
    let earlier: LimitWait = serde_json::from_value(earlier).unwrap();
    assert_eq!(earlier.unsaid, None);
}

/// A window shows only a wait that has something to wait for.
#[test]
fn a_wait_is_unannounced_until_it_says_what_it_waits_for() {
    let mut wait = stopped(HOUR);
    assert!(wait.unannounced());
    wait.waits_for = until(None);
    assert!(!wait.unannounced());
    wait.waits_for = None;
    wait.phase = WaitPhase::Ended;
    assert!(!wait.unannounced());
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

/// The update finds each chat of the earlier version, under its lineage. What
/// is known of one stays so, and one that begins later was never unknown.
#[test]
fn a_chat_from_before_an_update_is_known_as_such_until_its_mode_is() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let join = |registry: &Registry, session: TerminalId, lineage: TerminalId| {
        let insert = "INSERT INTO session_lineages(session_id, lineage) VALUES (?1, ?2)";
        let ids = [session.to_string(), lineage.to_string()];
        registry.db.execute(insert, ids).unwrap();
    };
    let [first, successor, second, later] = std::array::from_fn(|_| TerminalId::new());
    let registry = Registry::at(&path).unwrap();
    join(&registry, first, first);
    join(&registry, successor, first);
    join(&registry, second, second);
    drop(registry);
    super::super::schema::downgrade(&path, 65).unwrap();

    let mut registry = Registry::at(&path).unwrap();
    join(&registry, later, later);
    for (chat, earlier) in [
        (first, true),
        (successor, true),
        (second, true),
        (later, false),
    ] {
        assert_eq!(registry.has_earlier_mode(chat).unwrap(), earlier);
    }
    // Neither loses the other.
    assert!(registry.owed_modes().unwrap().is_empty());
    let owed: BTreeMap<String, String> = [("conversation".into(), "plan".into())].into();
    registry.save_owed_modes(&owed).unwrap();
    registry.settle_earlier_mode(successor).unwrap();
    assert_eq!(registry.owed_modes().unwrap(), owed);
    registry.save_owed_modes(&BTreeMap::new()).unwrap();
    drop(registry);

    let registry = Registry::at(&path).unwrap();
    for (chat, earlier) in [(first, false), (successor, false), (second, true)] {
        assert_eq!(registry.has_earlier_mode(chat).unwrap(), earlier);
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

/// `asking_actor` and `asking_revision` round-trip through SQLite while
/// `WaitPhase::Asking`, stay valid across new-daemon metadata edits, fail
/// closed if an older daemon edits the row (bumping `revision` while preserving
/// unknown fields via `over_stored`), are removed from stored JSON when
/// cleared, and decode as `None` on legacy rows.
#[test]
fn a_wait_keeps_and_clears_asking_actor_across_updates() {
    let (mut registry, _directory) = registry();
    let actor = uuid::Uuid::new_v4();
    let mut wait = registry.follow_limit_stop(stopped(HOUR)).unwrap();
    let lineage = wait.lineage;

    let raw_record = |registry: &Registry| -> String {
        registry
            .db
            .query_row(
                "SELECT record FROM chat_limit_waits WHERE lineage = ?1",
                [lineage.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };

    wait.begin_asking(Some(actor));
    assert!(registry.change_limit_wait(&mut wait).unwrap());

    let mut saved = registry.limit_wait(lineage).unwrap().unwrap();
    assert_eq!(saved.phase, WaitPhase::Asking);
    assert_eq!(saved.asking_actor, Some(actor));
    assert_eq!(saved.asking_revision, Some(saved.revision));
    assert_eq!(saved.current_asking_actor(), Some(actor));
    let raw = raw_record(&registry);
    assert!(raw.contains("asking_actor"));
    assert!(raw.contains("asking_revision"));

    // Metadata-only updates made by this daemon preserve the valid
    // `asking_actor` by advancing `asking_revision` alongside `revision`.
    saved.kept.model = Some("sonnet".into());
    assert!(registry.change_limit_wait(&mut saved).unwrap());
    let updated = registry.limit_wait(lineage).unwrap().unwrap();
    assert_eq!(updated.current_asking_actor(), Some(actor));
    assert_eq!(updated.asking_revision, Some(updated.revision));

    // A row saved by an older daemon without `asking_actor`/`asking_revision`
    // decodes as `None`.
    let mut earlier = serde_json::to_value(&updated).unwrap();
    assert!(
        earlier
            .as_object_mut()
            .unwrap()
            .remove("asking_actor")
            .is_some()
    );
    assert!(
        earlier
            .as_object_mut()
            .unwrap()
            .remove("asking_revision")
            .is_some()
    );
    let earlier: LimitWait = serde_json::from_value(earlier).unwrap();
    assert_eq!(earlier.asking_actor, None);
    assert_eq!(earlier.asking_revision, None);
    assert_eq!(earlier.current_asking_actor(), None);

    // Simulate a `new -> old -> new` downgrade edit: an older daemon edits the
    // row (bumping SQLite `revision` while `over_stored` preserves the unknown
    // `asking_actor` and `asking_revision` keys verbatim). On upgrade back to
    // the new daemon, `asking_revision != Some(revision)` fails closed and a
    // subsequent save scrubs the stale keys.
    registry
        .db
        .execute(
            "UPDATE chat_limit_waits SET revision = revision + 1 WHERE lineage = ?1",
            [lineage.to_string()],
        )
        .unwrap();
    let mut downgraded = registry.limit_wait(lineage).unwrap().unwrap();
    assert_eq!(downgraded.asking_actor, Some(actor));
    assert_ne!(downgraded.asking_revision, Some(downgraded.revision));
    assert_eq!(
        downgraded.current_asking_actor(),
        None,
        "revision mismatch after an older daemon edit must fail closed"
    );
    assert!(registry.change_limit_wait(&mut downgraded).unwrap());
    let scrubbed = registry.limit_wait(lineage).unwrap().unwrap();
    assert_eq!(scrubbed.asking_actor, None);
    assert_eq!(scrubbed.asking_revision, None);
    let raw = raw_record(&registry);
    assert!(!raw.contains("asking_actor"));
    assert!(!raw.contains("asking_revision"));

    // Clearing `asking_actor` via `change_limit_wait` (`over_stored`) removes
    // both keys from stored JSON.
    let mut wait = scrubbed;
    wait.begin_asking(Some(actor));
    assert!(registry.change_limit_wait(&mut wait).unwrap());
    assert!(raw_record(&registry).contains("asking_actor"));
    wait.phase = WaitPhase::Waiting;
    wait.clear_asking();
    assert!(registry.change_limit_wait(&mut wait).unwrap());
    let cleared = registry.limit_wait(lineage).unwrap().unwrap();
    assert_eq!(cleared.phase, WaitPhase::Waiting);
    assert_eq!(cleared.asking_actor, None);
    assert_eq!(cleared.asking_revision, None);
    let raw = raw_record(&registry);
    assert!(
        !raw.contains("asking_actor") && !raw.contains("asking_revision"),
        "clearing asking metadata must remove both keys from stored JSON"
    );
}
