use super::super::tests::{agent_in_a_turn, fixture};
use super::*;
use crate::{
    agent_execution::{
        AcceptanceError, Accepted, Destination, HostedSession, Origin, State, Submit,
    },
    chat::waiting_work::For,
    host::model::{ADDITIONS_SCHEMA, Registry, SCHEMA_VERSION, schema},
};

fn accept(registry: &mut Registry, request: &Submit, to: Destination, key: &str) -> Accepted {
    let request = Submit {
        destination: to,
        prompt: format!("Prompt of {key}"),
        idempotency_key: key.into(),
        ..request.clone()
    };
    registry.submit_agent(&Origin::User, &request, 1).unwrap()
}

fn hold(registry: &Registry, subject: impl std::fmt::Display) {
    registry.hold_for_newer(&subject.to_string());
}

fn queued(registry: &Registry) -> Vec<RunId> {
    let queued = registry.queued_agent_runs().unwrap();
    queued.iter().map(|accepted| accepted.run.id).collect()
}

#[test]
fn what_a_later_version_marked_waits_for_it() {
    let (mut registry, directory, request) = fixture();
    registry.use_concurrency(crate::agent_execution::concurrency::Setting::fixed(1));
    let by_run = accept(
        &mut registry,
        &request,
        request.destination.clone(),
        "by-run",
    );
    hold(&registry, by_run.run.id);
    // It takes no agent's slot while it waits.
    let by_agent = accept(
        &mut registry,
        &request,
        request.destination.clone(),
        "by-agent",
    );
    hold(&registry, by_agent.agent.id);
    // Nor does it keep back the update that it waits for.
    assert_eq!(registry.agent_update_holds(None).unwrap(), []);
    let free = accept(&mut registry, &request, request.destination.clone(), "free");
    assert_eq!(queued(&registry), [free.run.id]);
    for held in [&by_run, &by_agent] {
        assert!(!registry.claim_agent_dispatch(held, 2).unwrap());
        assert!(registry.agent_run_is_queued(held.run.id).unwrap());
        assert!(registry.agent_run_waits_for_newer(held.run.id).unwrap());
        let waiting = registry.waiting_agent_runs(held.agent.id).unwrap();
        assert!(waiting.iter().all(|run| run.waits == For::Newer));
        assert_eq!(waiting.len(), 1);
    }
    let marked = |agent| registry.agent_waits_for_newer(agent).unwrap();
    assert!(marked(by_agent.agent.id) && !marked(by_run.agent.id));

    // The version that marked them takes the marks away, or knows the feature.
    registry
        .db
        .execute(
            "DELETE FROM holds WHERE subject = ?1",
            [by_run.run.id.to_string()],
        )
        .unwrap();
    assert_eq!(queued(&registry), [by_run.run.id, free.run.id]);
    assert!(registry.claim_agent_dispatch(&by_run, 2).unwrap());
    drop(registry);

    // One from before holds would send the other without what it needs.
    let path = directory.path().join("model.sqlite3");
    assert_eq!(
        schema::downgrade(&path, ADDITIONS_SCHEMA - 1).unwrap(),
        Some(SCHEMA_VERSION)
    );
    let registry = Registry::at(&path).unwrap();
    let ended = registry.agent_run(by_agent.run.id).unwrap();
    assert_eq!(ended.state, State::Cancelled);
    assert_eq!(
        ended.result.diagnostic,
        Some(format!("{NOT_SENT_BY_OLDER}\n\nPrompt of by-agent"))
    );
    for kept in [by_run, free] {
        assert_eq!(registry.agent_run(kept.run.id).unwrap(), kept.run);
    }
}

/// Those ahead of a marked run go as usual. It and all behind it wait.
#[test]
fn what_is_queued_behind_a_marked_run_waits_for_it() {
    let (mut registry, _directory, request) = fixture();
    let (running, _session) = agent_in_a_turn(&mut registry, &request);
    let agent = running.agent.id;
    let [ahead, marked, behind] = ["ahead", "marked", "behind"].map(|key| {
        accept(&mut registry, &request, Destination::Existing(agent), key)
            .run
            .id
    });
    hold(&registry, marked);
    let waits: Vec<_> = registry
        .waiting_agent_runs(agent)
        .unwrap()
        .into_iter()
        .map(|run| (run.id, run.waits))
        .collect();
    assert_eq!(
        waits,
        [
            (ahead, For::Turn),
            (marked, For::Newer),
            (behind, For::Newer)
        ]
    );
}

/// A mark on a run alone doesn't keep its conversation from being opened.
#[test]
fn a_marked_agent_is_found_by_its_session_or_its_conversation() {
    let (mut registry, _directory, request) = fixture();
    let (running, session) = agent_in_a_turn(&mut registry, &request);
    let HostedSession::Chat(chat) = session else {
        unreachable!()
    };
    let conversation = chat.launch.session_id.as_deref();
    let elsewhere = TerminalId::new();
    let waits = |session: TerminalId, conversation: Option<&str>| {
        registry
            .conversation_waits_for_newer([session], conversation)
            .unwrap()
    };
    hold(&registry, running.run.id);
    assert!(!waits(chat.id, conversation) && !waits(elsewhere, conversation));
    hold(&registry, running.agent.id);
    assert!(waits(chat.id, None) && waits(elsewhere, conversation));
    assert!(!waits(elsewhere, None) && !waits(elsewhere, Some("another")));
}

#[test]
fn a_marked_run_under_way_still_takes_its_slot() {
    let (mut registry, _directory, request) = fixture();
    registry.use_concurrency(crate::agent_execution::concurrency::Setting::fixed(1));
    let (running, _session) = agent_in_a_turn(&mut registry, &request);
    hold(&registry, running.agent.id);
    let next = Submit {
        idempotency_key: "next".into(),
        ..request
    };
    let AcceptanceError::LimitReached(refusal) =
        registry.submit_agent(&Origin::User, &next, 1).unwrap_err()
    else {
        panic!("there is no room beside it");
    };
    assert_eq!(refusal.holders[0].agent, running.agent.id);
}

#[test]
fn what_a_later_version_marked_does_not_go_on_in_one_before_holds() {
    let (mut registry, directory, request) = fixture();
    let held = accept(&mut registry, &request, request.destination.clone(), "held");
    registry
        .db
        .execute(
            "INSERT INTO agent_run_update_resumptions(run) VALUES (?1)",
            [held.run.id.to_string()],
        )
        .unwrap();
    hold(&registry, held.agent.id);
    drop(registry);
    let path = directory.path().join("model.sqlite3");
    schema::downgrade(&path, ADDITIONS_SCHEMA - 1).unwrap();
    let registry = Registry::at(&path).unwrap();
    let ended = registry.agent_run(held.run.id).unwrap();
    assert_eq!(ended.state, State::Interrupted);
    assert_eq!(ended.result.diagnostic.as_deref(), Some(STOPPED_BY_OLDER));
    let left: i64 = registry
        .db
        .query_row(
            "SELECT count(*) FROM agent_run_update_resumptions",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}
