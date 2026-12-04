use super::*;

#[test]
fn retries_started_before_recording_finished() {
    recovers_after_write_failure(
        "observation_retry::retries_started_before_recording_finished",
        "running",
        State::Accepted,
    );
}

#[test]
fn retries_finished_and_releases_the_next_run() {
    recovers_after_write_failure(
        "observation_retry::retries_finished_and_releases_the_next_run",
        "succeeded",
        State::Running,
    );
}

#[test]
fn stop_preserves_a_completed_actors_pending_result() {
    let name = "host::agent_execution::tests::observation_retry::stop_preserves_a_completed_actors_pending_result";
    if isolated(name).is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request, root);
    let (session, handle, _) = local_actor(&host, first.agent.id);
    let db = rusqlite::Connection::open(&path).unwrap();
    reject_updates_to(&db, "succeeded");
    finish_held_prompt(&handle, root);
    handle.close().unwrap();

    // Stop must leave the outcome available for retry when it cannot save it.
    assert!(
        stopped(&host, &session)
            .unwrap_err()
            .contains("injected provider observation write failure")
    );
    let store = registry(&host).unwrap();
    let before = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(before.state, State::Running);

    db.execute_batch("DROP TRIGGER reject_observation").unwrap();
    stopped(&host, &session).unwrap();
    let finished = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(finished.state, State::Succeeded);
    assert_eq!(finished.result.text, "SERVICE_RESULT_1");
    assert_eq!(finished.revision, before.revision + 1);
}

#[test]
fn queued_outcome_cannot_settle_a_replacement_actor() {
    let name = "host::agent_execution::tests::observation_retry::queued_outcome_cannot_settle_a_replacement_actor";
    if isolated(name).is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let first = busy_agent(&host, request, root);
    let db = rusqlite::Connection::open(&path).unwrap();
    reject_updates_to(&db, "succeeded");
    let (session, handle, instance) = local_actor(&host, first.agent.id);
    let session = session.id;
    finish_held_prompt(&handle, root);
    let store = registry(&host).unwrap();
    let running = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(running.state, State::Running);

    // The durable descriptor still matches, but the pending evidence belongs
    // to the original execution instance, whose authority has been replaced.
    let replace_instance = |instance| {
        host.lock()
            .unwrap()
            .chats
            .get_mut(&session)
            .unwrap()
            .execution_instance = instance;
    };
    replace_instance(uuid::Uuid::new_v4());
    db.execute_batch("DROP TRIGGER reject_observation").unwrap();
    flush_observations(&host, session, instance).unwrap();
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap(),
        running
    );

    replace_instance(instance);
    close(&host, &Authority::default(), first.agent.id).unwrap();
}

fn local_actor(
    host: &SharedHost,
    agent: AgentId,
) -> (chat::Session, chat::runtime::Handle, uuid::Uuid) {
    let store = registry(host).unwrap();
    let HostedSession::Chat(session) = store.lock().unwrap().agent(agent).unwrap().session.unwrap()
    else {
        panic!("expected a managed native chat");
    };
    let state = host.lock().unwrap();
    let record = &state.chats[&session.id];
    (
        record.session.clone(),
        record.handle.clone(),
        record.execution_instance,
    )
}

fn reject_updates_to(db: &rusqlite::Connection, state: &str) {
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_observation BEFORE UPDATE OF state ON agent_runs
         WHEN NEW.state = '{state}'
         BEGIN SELECT RAISE(ABORT, 'injected provider observation write failure'); END;"
    ))
    .unwrap();
}

fn finish_held_prompt(handle: &chat::runtime::Handle, root: &Path) {
    assert!(handle.actor_identity().is_none(), "expected a local actor");
    assert!(!handle.is_idle(), "the fixture is holding the first turn");
    std::fs::write(root.join("cleanup-release"), "").unwrap();
    eventually(
        || handle.is_idle(),
        "provider never finished the first turn",
    );
    // The actor answers after finishing its current frame, including the
    // run observation that comes after updating the snapshot.
    handle.check_update_readiness().unwrap();
}

fn recovers_after_write_failure(test: &str, rejected: &str, blocked: State) {
    let name = format!("host::agent_execution::tests::{test}");
    if isolated(&name).is_some() {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    reject_updates_to(&db, rejected);

    let courier = mailbox::Courier::start(&host).unwrap();
    let first = busy_agent(&host, request.clone(), root);
    let [next] = queue_in_order(&host, &request, first.agent.id, &[1])[..] else {
        panic!("one queued run expected");
    };
    let store = registry(&host).unwrap();
    let (_, handle, _) = local_actor(&host, first.agent.id);
    finish_held_prompt(&handle, root);

    let before = store.lock().unwrap().agent_run(first.run.id).unwrap();
    assert_eq!(before.state, blocked);
    assert_eq!(before.provider_key.is_some(), blocked == State::Running);
    assert!(store.lock().unwrap().agent_run_is_queued(next).unwrap());
    assert_eq!(prompts(root), 1);

    // No new provider observation or explicit queue wake follows recovery.
    db.execute_batch("DROP TRIGGER reject_observation").unwrap();
    let finished = settled(&host, first.run.id);
    assert_eq!(finished.state, State::Succeeded);
    assert!(finished.provider_key.is_some());
    assert_eq!(finished.result.text, "SERVICE_RESULT_1");
    let transitions = if blocked == State::Accepted { 2 } else { 1 };
    assert_eq!(finished.revision, before.revision + transitions);
    let followup = settled(&host, next);
    assert_eq!(followup.state, State::Succeeded);
    assert_eq!(followup.result.text, "SERVICE_RESULT_2");
    assert_eq!(
        store.lock().unwrap().agent_run(first.run.id).unwrap(),
        finished
    );
    assert_eq!(prompts(root), 2);
    drop(courier);
    close(&host, &Authority::default(), first.agent.id).unwrap();
}
