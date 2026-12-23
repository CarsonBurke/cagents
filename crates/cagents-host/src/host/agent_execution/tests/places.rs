//! The places agents hold, as a person sees and frees them.

use super::*;
use crate::agent_execution::concurrency::{Caller, Change, Limits, Setting};

#[test]
fn a_person_sees_what_holds_a_place_and_closes_an_interrupted_agent() {
    if isolated("host::agent_execution::tests::places::a_person_sees_what_holds_a_place_and_closes_an_interrupted_agent")
        .is_some()
    {
        return;
    }
    let (host, request, path) = fixture();
    let configuration = path.parent().unwrap().join("limits");
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let agent = first.agent.id;
    let store = registry(&host).unwrap();
    store
        .lock()
        .unwrap()
        .use_concurrency(Setting::in_directory(configuration));
    // A finished agent holds none.
    let before = super::super::places::answer(&host, None).unwrap();
    assert_eq!(before.limits, Limits::default());
    assert_eq!(before.holders, []);

    let run = {
        let mut store = store.lock().unwrap();
        let lost = store
            .submit_agent(
                &crate::agent_execution::Origin::User,
                &Submit {
                    destination: Destination::Existing(agent),
                    prompt: "A prompt whose delivery cannot be proved".into(),
                    idempotency_key: "lost-turn".into(),
                    ..request
                },
                now(),
            )
            .unwrap();
        assert!(store.claim_agent_dispatch(&lost, now()).unwrap());
        store.interrupt_unproven_agent_runs(now()).unwrap();
        lost.run.id
    };
    let limits = Limits {
        per_caller: 4,
        total: 12,
    };
    let held = super::super::places::answer(
        &host,
        Some(Change::Limits {
            per_caller: Some(limits.per_caller),
            total: Some(limits.total),
        }),
    )
    .unwrap();
    assert_eq!(held.limits, limits);
    assert_eq!(held.problem, None);
    let [place] = &held.holders[..] else {
        panic!("one agent holds a place: {held:?}");
    };
    assert_eq!((place.holder.agent, place.holder.run), (agent, run));
    assert_eq!(place.holder.state, State::Interrupted);
    assert_eq!(place.caller, Caller::Person);
    assert!(place.session.is_some());

    // The reply carries it as JSON.
    let json = serde_json::to_string(&held).unwrap();
    assert_eq!(
        serde_json::from_str::<crate::agent_execution::concurrency::Places>(&json).unwrap(),
        held
    );

    // Only the interruption that was shown closes it.
    assert!(
        super::super::places::answer(
            &host,
            Some(Change::CloseInterrupted {
                agent,
                run: first.run.id
            })
        )
        .is_err()
    );
    // Nor is one closed that this daemon couldn't take over from the last,
    // while its helper runs.
    {
        use crate::daemon::holder_registry::{Kind, Process, Record, directory};
        let session = chat_of(&host, agent);
        let (chat, boot) = {
            let mut state = host.lock().unwrap();
            let boot = state.proof().boot_id.clone();
            (state.chats.remove(&session).unwrap(), boot)
        };
        let helper = Process::read(std::process::id() as i32).unwrap();
        let record = Record {
            version: 4,
            build: None,
            kind: Kind::Native,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal: session,
            holder: helper.clone(),
            root: helper,
        };
        let holders = directory(Kind::Native).unwrap();
        crate::secure_file::prepare_private_directory(&holders).unwrap();
        record.create(&holders).unwrap();
        let error =
            super::super::places::answer(&host, Some(Change::CloseInterrupted { agent, run }))
                .unwrap_err();
        assert!(error.contains("may still be working"), "{error}");
        record.remove(&holders);
        host.lock().unwrap().chats.insert(session, chat);
    }
    let after =
        super::super::places::answer(&host, Some(Change::CloseInterrupted { agent, run })).unwrap();
    assert_eq!(after.holders, []);
    assert!(store.lock().unwrap().agent(agent).unwrap().closed);
}

/// An interruption that still stands says nothing of what the agent was asked
/// for since: here its turn is over, and a subagent of its goes on.
#[test]
fn an_interrupted_agent_whose_subagent_works_is_not_closed() {
    if isolated("host::agent_execution::tests::places::an_interrupted_agent_whose_subagent_works_is_not_closed")
        .is_some()
    {
        return;
    }
    let (host, mut request, path) = fixture();
    std::fs::write(path.parent().unwrap().join("courier-release"), "").unwrap();
    request.prompt = "COURIER_BACKGROUND".into();
    let first = submit(&host, &Authority::default(), request.clone()).unwrap();
    assert_eq!(settled(&host, first.run.id).state, State::Succeeded);
    let agent = first.agent.id;
    let session = chat_of(&host, agent);
    let handle = host.lock().unwrap().chats[&session].handle();
    eventually(
        || !handle.background_stops().turn,
        "the turn never came to rest",
    );
    let run = {
        let store = registry(&host).unwrap();
        let mut store = store.lock().unwrap();
        let lost = store
            .submit_agent(
                &crate::agent_execution::Origin::User,
                &Submit {
                    destination: Destination::Existing(agent),
                    prompt: "A prompt whose delivery cannot be proved".into(),
                    idempotency_key: "lost-turn".into(),
                    ..request
                },
                now(),
            )
            .unwrap();
        assert!(store.claim_agent_dispatch(&lost, now()).unwrap());
        store.interrupt_unproven_agent_runs(now()).unwrap();
        lost.run.id
    };
    let held = super::super::places::answer(&host, None).unwrap();
    assert_eq!(held.holders[0].holder.state, State::Running);
    let error = super::super::places::answer(&host, Some(Change::CloseInterrupted { agent, run }))
        .unwrap_err();
    assert!(error.contains("working again"), "{error}");
    assert_eq!(handle.background_stops().subagents, ["courier-child"]);
}
