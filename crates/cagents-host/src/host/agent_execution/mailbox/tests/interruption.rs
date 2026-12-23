use super::*;
use crate::{
    agent_execution::{Destination, HostedSession, Operation, Reply, State as RunState, Submit},
    host::{
        agent_execution::{
            now, submit,
            tests::{fixture, isolated},
        },
        fixture_test::libtest_name,
    },
    terminal_ipc::{ClientRequest, ServerResponse},
};

#[test]
fn immediate_delivery_waits_for_the_owners_acknowledgement() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::immediate_delivery_waits_for_the_owners_acknowledgement"
    )))
    .is_some()
    {
        return;
    }
    mail_follows_the_owners_continuation(Operation::Deliver);
}

#[test]
fn courier_delivery_waits_for_the_owners_acknowledgement() {
    if isolated(libtest_name(concat!(
        module_path!(),
        "::courier_delivery_waits_for_the_owners_acknowledgement"
    )))
    .is_some()
    {
        return;
    }
    mail_follows_the_owners_continuation(Operation::Send);
}

fn mail_follows_the_owners_continuation(post: fn(Outgoing) -> Operation) {
    let (host, mut request, path) = fixture();
    request.prompt = "QUEUE_ORDER_1 Open the conversation".into();
    let authority = Authority::default();
    let first = submit(&host, &authority, request.clone()).unwrap();
    let agent = first.agent.id;
    let registry = registry(&host).unwrap();
    let run = |id| registry.lock().unwrap().agent_run(id).unwrap();
    await_condition(
        || run(first.run.id).state == RunState::Succeeded,
        "the first run did not settle",
    );
    let HostedSession::Chat(session) = registry
        .lock()
        .unwrap()
        .agent(agent)
        .unwrap()
        .session
        .unwrap()
    else {
        panic!("the fixture must host the agent in a chat");
    };
    let idle = || host.lock().unwrap().chats[&session.id].handle().is_idle();
    await_condition(idle, "the first run did not leave an idle conversation");

    let interrupted = {
        let mut registry = registry.lock().unwrap();
        let lost = registry
            .submit_agent(
                &Origin::User,
                &Submit {
                    destination: Destination::Existing(agent),
                    prompt: "An earlier prompt with an unknown outcome".into(),
                    idempotency_key: "interrupted-before-delivery".into(),
                    ..request.clone()
                },
                now(),
            )
            .unwrap();
        assert!(registry.claim_agent_dispatch(&lost, now()).unwrap());
        registry.interrupt_unproven_agent_runs(now()).unwrap();
        assert!(registry.agent_has_unverified_run(agent).unwrap());
        lost.run.id
    };
    assert_eq!(run(interrupted).state, RunState::Interrupted);

    // Use the live courier handle, but drive its scans explicitly so a
    // background scan cannot mask the immediate request's behavior.
    let (seal, frames) = (
        host.services().mailbox_seal().unwrap(),
        host.services().delivered_frames(),
    );
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        seal,
        frames,
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        continuations: Default::default(),
        scanned_generation: Mutex::default(),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    host.services().set_mailbox(Some(courier.clone()));

    let call = |operation| {
        crate::host::client::process_request(
            &host,
            0,
            ClientRequest::Agent {
                authority: authority.clone(),
                operation,
            },
        )
        .unwrap()
        .0
    };
    let ServerResponse::Agent(posted) = call(post(Outgoing {
        to: To::Session(agent.to_string()),
        body: "QUEUE_ORDER_3 Review the result".into(),
        wait_ms: None,
    })) else {
        panic!("expected an agent reply");
    };
    let message = match posted {
        Reply::Handed(handed) => {
            assert!(
                matches!(handed.agent, Some(Handoff::Held { agent: owner, .. }) if owner == agent)
            );
            assert!(
                handed.delivery.taken.is_none(),
                "immediate delivery bypassed the interruption"
            );
            handed.delivery.sent.message
        }
        Reply::Delivered(delivery) => {
            courier.deliver_messages(&host, &BTreeMap::new()).unwrap();
            delivery.sent.message
        }
        other => panic!("expected a sent message receipt, got {other:?}"),
    };
    let stored = || {
        registry
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        stored().state,
        State::Pending,
        "mail bypassed the interruption"
    );
    // A plain hand-over can have picked a conversation before the
    // interruption was recorded. The claim checks custody again.
    assert!(courier.hand_now(&host, &message).unwrap().is_none());
    assert_eq!(stored().state, State::Pending);
    let order = || std::fs::read_to_string(path.with_file_name("order")).unwrap();
    assert_eq!(order(), "1\n");

    let ServerResponse::Agent(Reply::Prompted { accepted, .. }) =
        call(Operation::ContinueInterrupted {
            interrupted,
            request: Submit {
                destination: Destination::Existing(agent),
                prompt: "QUEUE_ORDER_2 Continue after inspecting the interruption".into(),
                idempotency_key: "acknowledged-before-delivery".into(),
                ..request
            },
        })
    else {
        panic!("expected a tracked continuation");
    };
    await_condition(
        || run(accepted.run.id).state == RunState::Succeeded && idle(),
        "the owner's continuation did not settle",
    );
    assert_eq!(order(), "1\n2\n");
    courier.deliver_messages(&host, &BTreeMap::new()).unwrap();
    let request = message_run(agent, &message, &courier.0.seal);
    let delivery = registry
        .lock()
        .unwrap()
        .previous_agent_acceptance(&Origin::User, &request)
        .unwrap()
        .expect("the courier must give the waiting mail as a managed run");
    await_condition(
        || run(delivery.run.id).state == RunState::Succeeded,
        "the waiting mail did not settle after acknowledgement",
    );
    courier.deliver_messages(&host, &BTreeMap::new()).unwrap();
    assert_eq!(stored().state, State::Delivered);
    assert_eq!(order(), "1\n2\n3\n");
    super::super::super::close(&host, &authority, agent).unwrap();
}

fn await_condition(mut condition: impl FnMut() -> bool, failure: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{failure}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
