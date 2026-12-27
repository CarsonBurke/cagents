use super::*;
use crate::{
    agent_execution::{Operation, Reply, Start, State as RunState, Submit},
    host::{
        agent_execution::{
            close, process, status, submit,
            tests::{eventually, fixture, isolated, settled},
        },
        fixture_test::libtest_name,
    },
    model::AgentId,
};
use std::path::Path;

struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "");
    }
}

fn prompts(root: &Path) -> usize {
    std::fs::read_to_string(root.join("prompts"))
        .unwrap_or_default()
        .lines()
        .count()
}

fn session_authority(host: &SharedHost, agent: AgentId) -> (TerminalId, Authority) {
    let store = registry(host).unwrap();
    let store = store.lock().unwrap();
    let session = store.agent(agent).unwrap().session.unwrap().id();
    let authority = store.retained_agent_authority(session).unwrap();
    (session, authority)
}

fn spawn_child(host: &SharedHost, parent_authority: &Authority, mut request: Submit) -> Accepted {
    request.idempotency_key = "child-worker".into();
    request.prompt = "Work on the subtask".into();
    let child = submit(host, parent_authority, request).unwrap();
    assert_eq!(settled(host, child.run.id).state, RunState::Succeeded);
    child
}

fn busy_parent(host: &SharedHost, mut request: Submit, root: &Path) -> (Accepted, Release) {
    let release = Release(root.join("cleanup-release"));
    // Titled by its first line, which the frame of its child's task names:
    // the marker must hold only the parent's own turn.
    request.prompt = "Keep busy\nHOLD_CLEANUP_BUSY".into();
    let parent = submit(host, &Authority::default(), request).unwrap();
    eventually(
        || root.join("cleanup-busy").exists(),
        "the parent provider never began its held turn",
    );
    (parent, release)
}

#[test]
fn child_ask_parent_wakes_busy_parent_inbox_without_duplicate_turn() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::child_ask_parent_wakes_busy_parent_inbox_without_duplicate_turn"
    )))
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let (parent, release) = busy_parent(&host, request.clone(), root);
    let (_, parent_authority) = session_authority(&host, parent.agent.id);
    let child = spawn_child(&host, &parent_authority, request);
    let (_, child_authority) = session_authority(&host, child.agent.id);
    assert_eq!(prompts(root), 2);

    let courier = Courier::start(&host).unwrap();
    let Reply::Handed(handed) = process(
        &host,
        child_authority.clone(),
        Operation::Deliver(Outgoing {
            to: To::Parent,
            body: "Need a decision before editing".into(),
            wait_ms: Some(60_000),
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    assert_eq!(
        handed.agent,
        Some(Handoff::Waiting {
            agent: parent.agent.id,
            behind: Some(parent.run.id),
        })
    );
    assert!(handed.delivery.taken.is_none());
    let question = handed.delivery.sent.message;

    // A courier scan leaves the question pending while the parent's run is
    // active rather than converting it into a queued follow-up run.
    courier.wake_and_wait_for_scan();
    {
        let store = registry(&host).unwrap();
        let store = store.lock().unwrap();
        assert_eq!(
            store.message(question.id).unwrap().unwrap().state,
            State::Pending
        );
        let unfinished: Vec<_> = store
            .unfinished_agent_runs(parent.agent.id)
            .unwrap()
            .into_iter()
            .map(|run| run.id)
            .collect();
        assert_eq!(unfinished, vec![parent.run.id]);
    }

    // `cagents agent wait` polls PeekInbox + AcknowledgeInbox while mid-turn.
    let Reply::Inbox(peeked) = process(
        &host,
        parent_authority.clone(),
        Operation::PeekInbox(Inbox {
            all: false,
            replies_to: None,
        }),
    )
    .unwrap() else {
        panic!("expected an inbox reply");
    };
    assert_eq!(peeked.len(), 1);
    assert_eq!(peeked[0].id, question.id);
    assert_eq!(peeked[0].body, "Need a decision before editing");
    assert_eq!(peeked[0].state, State::Pending);

    assert_eq!(
        process(
            &host,
            parent_authority.clone(),
            Operation::AcknowledgeInbox(Receipt {
                ids: vec![question.id],
            }),
        )
        .unwrap(),
        Reply::InboxAcknowledged
    );
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(question.id)
            .unwrap()
            .unwrap()
            .state,
        State::Read
    );

    // The parent answers in-turn and the waiting child sees the reply.
    let Reply::Handed(replied) = process(
        &host,
        parent_authority.clone(),
        Operation::Deliver(Outgoing {
            to: To::Sender(question.id.to_string()),
            body: "Go ahead".into(),
            wait_ms: None,
        }),
    )
    .unwrap() else {
        panic!("expected a handed reply receipt");
    };
    let Reply::Inbox(answers) = process(
        &host,
        child_authority.clone(),
        Operation::PeekInbox(Inbox {
            all: false,
            replies_to: Some(question.id),
        }),
    )
    .unwrap() else {
        panic!("expected a reply inbox response");
    };
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0].id, replied.delivery.sent.message.id);
    assert_eq!(answers[0].body, "Go ahead");
    assert_eq!(answers[0].reply_to, Some(question.id));
    assert_eq!(
        process(
            &host,
            child_authority,
            Operation::AcknowledgeInbox(Receipt {
                ids: vec![answers[0].id],
            }),
        )
        .unwrap(),
        Reply::InboxAcknowledged
    );

    // Finishing the parent's active turn triggers no duplicate follow-up run.
    drop(release);
    assert_eq!(settled(&host, parent.run.id).state, RunState::Succeeded);
    courier.wake_and_wait_for_scan();
    let (_, latest) = status(&host, &Authority::default(), parent.agent.id).unwrap();
    assert_eq!(latest.id, parent.run.id);
    assert_eq!(latest.state, RunState::Succeeded);
    assert_eq!(prompts(root), 2);

    drop(courier);
    close(&host, &parent_authority, child.agent.id).unwrap();
    close(&host, &Authority::default(), parent.agent.id).unwrap();
}

#[test]
fn unread_child_ask_delivers_after_busy_parent_turn_ends() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::unread_child_ask_delivers_after_busy_parent_turn_ends"
    )))
    .is_some()
    {
        return;
    }
    unread_child_message_delivers_after_busy_parent_turn_ends(Some(60_000));
}

#[test]
fn unread_child_send_delivers_after_busy_parent_turn_ends() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::unread_child_send_delivers_after_busy_parent_turn_ends"
    )))
    .is_some()
    {
        return;
    }
    unread_child_message_delivers_after_busy_parent_turn_ends(None);
}

fn unread_child_message_delivers_after_busy_parent_turn_ends(wait_ms: Option<u64>) {
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let (parent, release) = busy_parent(&host, request.clone(), root);
    let (_, parent_authority) = session_authority(&host, parent.agent.id);
    let child = spawn_child(&host, &parent_authority, request);
    let (_, child_authority) = session_authority(&host, child.agent.id);
    assert_eq!(prompts(root), 2);

    let courier = Courier::start(&host).unwrap();
    let Reply::Handed(handed) = process(
        &host,
        child_authority,
        Operation::Deliver(Outgoing {
            to: To::Parent,
            body: "Update from child".into(),
            wait_ms,
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    assert_eq!(
        handed.agent,
        Some(Handoff::Waiting {
            agent: parent.agent.id,
            behind: Some(parent.run.id),
        })
    );
    let message = handed.delivery.sent.message;

    courier.wake_and_wait_for_scan();
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
            .state,
        State::Pending
    );

    // Peek confirms the message is visible to a waiting parent without
    // consuming it; this parent never acknowledges or reads its inbox.
    let Reply::Inbox(peeked) = process(
        &host,
        parent_authority.clone(),
        Operation::PeekInbox(Inbox {
            all: false,
            replies_to: None,
        }),
    )
    .unwrap() else {
        panic!("expected an inbox reply");
    };
    assert_eq!(
        peeked.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![message.id]
    );

    // Once the active turn ends, the courier hands the unread message over
    // as the parent's next run so it is never lost.
    drop(release);
    assert_eq!(settled(&host, parent.run.id).state, RunState::Succeeded);
    eventually(
        || {
            status(&host, &Authority::default(), parent.agent.id)
                .unwrap()
                .1
                .id
                != parent.run.id
        },
        "the courier did not deliver the unread child message after the parent turn ended",
    );
    let (_, follow_up) = status(&host, &Authority::default(), parent.agent.id).unwrap();
    assert_eq!(settled(&host, follow_up.id).state, RunState::Succeeded);
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
            .state,
        State::Delivered
    );
    assert_eq!(prompts(root), 3);

    drop(courier);
    close(&host, &parent_authority, child.agent.id).unwrap();
    close(&host, &Authority::default(), parent.agent.id).unwrap();
}

#[test]
fn child_ask_parent_wakes_idle_parent_with_a_new_run() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::child_ask_parent_wakes_idle_parent_with_a_new_run"
    )))
    .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let root = path.parent().unwrap();
    let parent = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, parent.run.id).state, RunState::Succeeded);
    let (parent_session, parent_authority) = session_authority(&host, parent.agent.id);
    let child = spawn_child(&host, &parent_authority, request);
    let (_, child_authority) = session_authority(&host, child.agent.id);
    eventually(
        || {
            host.lock()
                .unwrap()
                .chats
                .get(&parent_session)
                .is_some_and(|record| record.handle().is_idle())
        },
        "the idle parent conversation never settled",
    );
    assert_eq!(prompts(root), 2);

    let Reply::Handed(handed) = process(
        &host,
        child_authority,
        Operation::Deliver(Outgoing {
            to: To::Parent,
            body: "Are you awake?".into(),
            wait_ms: Some(60_000),
        }),
    )
    .unwrap() else {
        panic!("expected a handed receipt");
    };
    let Some(Handoff::Run {
        agent,
        run,
        start: Start::Sent { resumed: false },
    }) = handed.agent
    else {
        panic!("an idle parent must start a wake-up run immediately: {handed:?}");
    };
    assert_eq!(agent, parent.agent.id);
    assert_eq!(settled(&host, run).state, RunState::Succeeded);
    let (_, latest) = status(&host, &Authority::default(), parent.agent.id).unwrap();
    assert_eq!(latest.id, run);
    assert_eq!(
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .message(handed.delivery.sent.message.id)
            .unwrap()
            .unwrap()
            .state,
        State::Delivered
    );
    assert_eq!(prompts(root), 3);

    close(&host, &parent_authority, child.agent.id).unwrap();
    close(&host, &Authority::default(), parent.agent.id).unwrap();
}
