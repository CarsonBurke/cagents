mod interruption;
mod wait_wakeup;

use super::*;
use crate::control::transcript_output::{Arrival, arrival_phrase};

#[test]
fn an_agent_name_matching_another_lineages_id_prefix_is_refused() {
    use crate::agent_execution::{HostedSession, Submit};

    let name = "host::agent_execution::mailbox::tests::an_agent_name_matching_another_lineages_id_prefix_is_refused";
    if super::super::tests::isolated(name).is_some() {
        return;
    }
    let (host, mut request, path) = super::super::tests::fixture();
    let store = registry(&host).unwrap();
    let mut store = store.lock().unwrap();
    let bind = |store: &mut crate::host::model::Registry, request: &Submit, id: TerminalId| {
        let accepted = store.submit_agent(&Origin::User, request, 1).unwrap();
        let recipe = crate::model::LaunchRecipe::shell(path.with_file_name("project")).unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(chat::Session {
                    id,
                    proof: None,
                    terminal: None,
                    native_continuity: Default::default(),
                    owned_codex_listener: None,
                    launch: chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe,
                        session_id: None,
                        draft_model: None,
                    },
                }),
            )
            .unwrap()
    };
    let id: TerminalId = "fade0000-0000-4000-8000-000000000001".parse().unwrap();
    let original: TerminalId = "face0000-0000-4000-8000-000000000001".parse().unwrap();
    let other = bind(&mut store, &request, id);
    assert_eq!(
        store
            .succeed(id, original, None, |_| false)
            .unwrap()
            .lineage,
        Lineage(original)
    );
    request.name = Some("face0000-0000".into());
    request.idempotency_key = "named".into();
    let named_session = "87650000-0000-4000-8000-000000000001".parse().unwrap();
    let named = bind(&mut store, &request, named_session);
    let resolve = |handle: &str| resolve(&store, &[], &Lineage, &Origin::User, handle);
    let error = resolve("face0000-0000").unwrap_err();
    assert!(
        error.contains("by name") && error.contains("by ID"),
        "{error}"
    );
    assert_eq!(resolve("fade0000-0000").unwrap(), Some(Lineage(original)));
    // One nothing runs or shows any more still says which conversation it was.
    let replaced: TerminalId = "0dd00000-0000-4000-8000-000000000001".parse().unwrap();
    drop(store.succeed(replaced, id, None, |_| false).unwrap());
    let resolve = |handle: &str| super::resolve(&store, &[], &Lineage, &Origin::User, handle);
    assert_eq!(resolve(&replaced.to_string()).unwrap(), None);
    for handle in [replaced.to_string().as_str(), "0DD00000"] {
        assert_eq!(earlier(&store, handle).unwrap(), Some(Lineage(original)));
    }
    assert_eq!(earlier(&store, "0dd0").unwrap(), None);
    assert_eq!(earlier(&store, "not an ID").unwrap(), None);
    assert_eq!(
        resolve(&other.id.to_string()).unwrap(),
        Some(Lineage(original))
    );
    assert_eq!(
        resolve(&named.id.to_string()).unwrap(),
        Some(Lineage(named_session))
    );
}

#[test]
fn duplicate_agent_names_refuse_owned_and_unowned_ambiguity() {
    use crate::agent_execution::{HostedSession, Submit};

    let name = "host::agent_execution::mailbox::tests::duplicate_agent_names_refuse_owned_and_unowned_ambiguity";
    if super::super::tests::isolated(name).is_some() {
        return;
    }
    let (host, mut request, path) = super::super::tests::fixture();
    let store = registry(&host).unwrap();
    let mut store = store.lock().unwrap();
    let bind = |store: &mut crate::host::model::Registry,
                origin: &Origin,
                request: &Submit,
                id: TerminalId| {
        let accepted = store.submit_agent(origin, request, 1).unwrap();
        let recipe = crate::model::LaunchRecipe::shell(path.with_file_name("project")).unwrap();
        store
            .bind_agent(
                accepted.agent.id,
                None,
                HostedSession::Chat(chat::Session {
                    id,
                    proof: None,
                    terminal: None,
                    native_continuity: Default::default(),
                    owned_codex_listener: None,
                    launch: chat::Launch {
                        provider: crate::agent::Provider::Claude,
                        recipe,
                        session_id: None,
                        draft_model: None,
                    },
                }),
            )
            .unwrap()
    };

    let parent_a = Origin::Child {
        parent: Lineage("aaaa0000-0000-4000-8000-000000000001".parse().unwrap()),
    };
    let parent_b = Origin::Child {
        parent: Lineage("bbbb0000-0000-4000-8000-000000000002".parse().unwrap()),
    };
    let first_session: TerminalId = "11111111-0000-4000-8000-000000000001".parse().unwrap();
    let second_session: TerminalId = "22222222-0000-4000-8000-000000000002".parse().unwrap();
    let third_session: TerminalId = "33333333-0000-4000-8000-000000000003".parse().unwrap();

    request.name = Some("reviewer".into());
    request.idempotency_key = "first".into();
    let first = bind(&mut store, &parent_a, &request, first_session);
    request.idempotency_key = "second".into();
    let second = bind(&mut store, &parent_b, &request, second_session);

    // Unowned caller sees ambiguity listing both IDs in sorted order; a caller
    // owning exactly one of the duplicates resolves to its own agent.
    let unowned = resolve(&store, &[], &Lineage, &Origin::User, "reviewer").unwrap_err();
    let mut expected = [first.id, second.id];
    expected.sort();
    let listed = expected
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(
        unowned,
        format!("Agent name \"reviewer\" is ambiguous. Use an agent ID from {listed}")
    );
    assert_eq!(
        resolve(&store, &[], &Lineage, &parent_a, " REVIEWER ").unwrap(),
        Some(Lineage(first_session))
    );
    assert_eq!(
        resolve(&store, &[], &Lineage, &parent_b, "reviewer").unwrap(),
        Some(Lineage(second_session))
    );

    // If a store ever holds two open agents with the same name and owner,
    // `send` must refuse as ambiguous rather than picking one arbitrarily.
    request.name = Some("reviewer-second".into());
    request.idempotency_key = "third".into();
    let third = bind(&mut store, &parent_a, &request, third_session);
    {
        let db = rusqlite::Connection::open(store.path()).unwrap();
        db.execute_batch("DROP INDEX agents_by_name;").unwrap();
        db.execute(
            "UPDATE agents SET record = json_set(record, '$.name', 'reviewer') WHERE id = ?1",
            [third.id.to_string()],
        )
        .unwrap();
    }

    let owned_dup = resolve(&store, &[], &Lineage, &parent_a, "reviewer").unwrap_err();
    let mut all = [first.id, second.id, third.id];
    all.sort();
    let all_listed = all
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(
        owned_dup,
        format!("Agent name \"reviewer\" is ambiguous. Use an agent ID from {all_listed}")
    );
    // The other owner still owns exactly one `reviewer` and resolves cleanly.
    assert_eq!(
        resolve(&store, &[], &Lineage, &parent_b, "reviewer").unwrap(),
        Some(Lineage(second_session))
    );
}

fn prompt_item(text: String) -> chat::Item {
    chat::Item {
        id: "courier-prompt".into(),
        role: chat::Role::User,
        content: chat::ItemContent::Text {
            text,
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    }
}

#[test]
fn delivery_evidence_survives_pruning_and_rollback_for_exact_predecessors() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let first = TerminalId::new();
    let next = TerminalId::new();
    let unrelated = TerminalId::new();
    let message = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(crate::agent_execution::Lineage(first)),
            session: Some(first),
            title: None,
            device: None,
        },
        reply_to: None,
        body: "Keep this message after inbox expiry".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 0,
    };
    let prompt = FramedPrompt::batch([&message], 0);

    {
        let mut registry = crate::host::model::Registry::at(&path).unwrap();
        drop(registry.succeed(next, first, None, |_| false).unwrap());
        registry.post_message(&message).unwrap();
        assert!(registry.deliver_message(message.id, first, 0).unwrap());
        let seal = Seal::new(registry.mailbox_key().unwrap());
        let frames = registry.open_delivered_frames().unwrap();
        let evidence = prompt.evidence(&seal, first);
        assert!(frames.record(first, &evidence).unwrap());
        assert!(!frames.record(first, &evidence).unwrap());
        assert_eq!(registry.prune_messages(1).unwrap(), 1);
    }
    // Cold rollback edits the workspace schema, then the matched upgrade
    // reopens it. The evidence survives both conversions.
    crate::host::model::Registry::downgrade_at(&path, 33).unwrap();
    let host = crate::host::service::test_host();
    assert!(
        host.lock()
            .unwrap()
            .install_model(crate::host::model::Registry::at(&path).unwrap())
    );
    {
        let registry = host.services().execution_registry().unwrap();
        let registry = registry.lock().unwrap();
        assert!(registry.message(message.id).unwrap().is_none());
    }
    let tampered = prompt_item(prompt.text.replace("Keep this", "Change this"));
    let item = prompt_item(prompt.text);
    for recipient in [first, next, unrelated] {
        let recognizer = super::recognizer(&host, recipient).unwrap();
        let retained = recognizer.delegate_to_retained_owner().into_recognizer();
        for recognizer in [recognizer.as_ref(), &retained] {
            assert_eq!(
                recognizer.recognized(&item).is_some(),
                recipient != unrelated
            );
            assert!(recognizer.recognized(&tampered).is_none());
        }
    }
}

#[test]
fn courier_defers_new_dispatch_and_wakes_when_the_update_releases_its_fence() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("run");
    let filename = if crate::instance::IS_DEVELOPMENT {
        "cagents-development-ui.lock.update"
    } else {
        "cagents-ui.lock.update"
    };
    let host = crate::host::service::test_host();
    {
        let state = host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            ))));
        state
            .services
            .set_mailbox_seal(Some(Arc::new(Seal::new([7; 32]))));
    }
    let courier = Courier::start_in(&host, Some(runtime.clone())).unwrap();
    courier.wait_for_scan(0);
    assert!(defers_for_update(&host), "a failed probe must defer work");
    std::fs::create_dir(&runtime).unwrap();
    assert!(
        !defers_for_update(&host),
        "a new request rechecks the fence"
    );

    let fence = crate::instance::owned_file_lock(
        std::fs::File::create(runtime.join(filename)).unwrap(),
        libc::LOCK_EX,
    )
    .unwrap();
    for _ in 0..2 {
        assert!(with_control(&host, || panic!("started during the update")).is_none());
    }
    let generation = {
        let state = courier.handle.0.state.lock().unwrap();
        assert!(state.update == UpdateWait::Held);
        state.generation
    };
    drop(fence);
    courier.wait_for_scan(generation + 1);
    assert!(courier.handle.0.state.lock().unwrap().update == UpdateWait::Open);
    assert_eq!(with_control(&host, || "delivered"), Some("delivered"));
}

/// A confirmed update's drain holds new work as its fence does, but
/// lets requests through to be accepted and held: only the fence refuses
/// them. Releasing the drain wakes the courier to start what it held.
#[test]
fn courier_holds_work_while_an_update_drains_without_refusing_it() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("run");
    std::fs::create_dir(&runtime).unwrap();
    let host = crate::host::service::test_host();
    {
        let state = host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(Arc::new(Mutex::new(
                crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
            ))));
        state
            .services
            .set_mailbox_seal(Some(Arc::new(Seal::new([7; 32]))));
    }
    let courier = Courier::start_in(&host, Some(runtime.clone())).unwrap();
    courier.wait_for_scan(0);
    assert!(!defers_for_update(&host));
    assert!(!refuses_for_update(&host));

    let drain = crate::instance::UpdateDrain::acquire_in(&runtime).unwrap();
    assert!(defers_for_update(&host), "a drain holds new work");
    assert!(
        !refuses_for_update(&host),
        "a drain accepts work to hold it"
    );
    assert!(with_control(&host, || panic!("started while draining")).is_none());
    let generation = {
        let state = courier.handle.0.state.lock().unwrap();
        assert!(state.update == UpdateWait::Held);
        state.generation
    };
    drop(drain);
    courier.wait_for_scan(generation + 1);
    assert!(courier.handle.0.state.lock().unwrap().update == UpdateWait::Open);
    assert_eq!(with_control(&host, || "delivered"), Some("delivered"));
}

#[test]
fn courier_requeues_a_claim_if_a_request_arrives_after_its_idle_scan() {
    use crate::{
        agent_execution::mailbox::Party, chat::runtime::courier_tests::RequestRaceFixture,
    };

    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(Mutex::new(
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    ));
    let session = TerminalId::new();
    let message = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            session: None,
            title: None,
            device: None,
        },
        reply_to: None,
        body: "Deliver exactly once after the outstanding approval clears".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::super::now(),
    };
    registry.lock().unwrap().post_message(&message).unwrap();
    let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Weak::new(),
        registry: registry.clone(),
        seal: Arc::new(Seal::new([7; 32])),
        frames: Some(frames.clone()),
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let recognizer = frames.recognizer(&courier.0.seal, vec![session]);
    let prompt = prompt_item(FramedPrompt::batch([&message], 0).text);
    let stored = || {
        registry
            .lock()
            .unwrap()
            .message(message.id)
            .unwrap()
            .unwrap()
    };
    let mut actor = RequestRaceFixture::new();
    // This is the courier's real eligibility observation. The gated adapter
    // step will publish a request before the queued prompt runs.
    assert!(actor.handle.is_idle());
    actor.begin_request();
    let delivery_courier = courier.clone();
    let delivery_handle = actor.handle.clone();
    let delivery_message = message.clone();
    struct Delivery(Option<std::thread::JoinHandle<Result<HandOver, String>>>);
    impl Delivery {
        fn finish(mut self) {
            self.0.take().unwrap().join().unwrap().unwrap();
        }
    }
    impl Drop for Delivery {
        fn drop(&mut self) {
            if let Some(worker) = self.0.take() {
                // The actor gate has a bounded failure path even if an
                // earlier assertion unwinds before explicit release.
                let _ = worker.join();
            }
        }
    }
    let delivery = Delivery(Some(std::thread::spawn(move || {
        delivery_courier
            .hand_over(
                std::slice::from_ref(&delivery_message),
                delivery_message.id,
                session,
                &delivery_handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .map(|(handed, _)| handed)
    })));
    actor.wait_for_queued_prompt();
    assert_eq!(
        stored().state,
        State::Delivered,
        "the real claim preceded dequeue"
    );
    actor.release_request();
    delivery.finish();
    let refused = stored();
    assert_eq!(refused.id, message.id);
    assert_eq!(
        refused.state,
        State::Pending,
        "refused mail must remain retryable"
    );
    assert_eq!(refused.to.session, None);
    assert!(recognizer.recognized(&prompt).is_none());
    assert_eq!(
        actor.prompt_count(),
        0,
        "an unanswered request cannot admit mail"
    );
    assert_eq!(actor.handle.requests().len(), 1);

    courier
        .hand_over(
            std::slice::from_ref(&message),
            message.id,
            session,
            &actor.handle,
            chat::runtime::CourierEntry::Prompt,
            Waits::PASS,
            false,
        )
        .unwrap();
    assert_eq!(stored().state, State::Pending);
    assert_eq!(
        actor.prompt_count(),
        0,
        "an unchanged request stays protected"
    );
    actor.clear_request();
    assert!(actor.handle.is_idle());
    courier
        .hand_over(
            std::slice::from_ref(&message),
            message.id,
            session,
            &actor.handle,
            chat::runtime::CourierEntry::Prompt,
            Waits::PASS,
            false,
        )
        .unwrap();
    let delivered = stored();
    assert_eq!(delivered.state, State::Delivered);
    assert_eq!(delivered.to.session, Some(session));
    assert!(recognizer.recognized(&prompt).is_some());
    assert_eq!(actor.prompt_count(), 1);
    courier
        .hand_over(
            std::slice::from_ref(&message),
            message.id,
            session,
            &actor.handle,
            chat::runtime::CourierEntry::Prompt,
            Waits::PASS,
            false,
        )
        .unwrap();
    assert_eq!(stored(), delivered);
    assert_eq!(
        actor.prompt_count(),
        1,
        "a settled message cannot be resubmitted"
    );
    actor.close();
}

#[test]
fn courier_keeps_delivery_after_actor_step_fails_with_queued_input() {
    use crate::{
        agent_execution::mailbox::Party, chat::runtime::courier_tests::RequestRaceFixture,
    };
    let directory = tempfile::tempdir().unwrap();
    let registry = Arc::new(Mutex::new(
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
    ));
    let session = TerminalId::new();
    let message = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            session: None,
            title: None,
            device: None,
        },
        reply_to: None,
        body: "Do not replay input after a failed actor step".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::super::now(),
    };
    registry.lock().unwrap().post_message(&message).unwrap();
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Weak::new(),
        registry: registry.clone(),
        seal: Arc::new(Seal::new([8; 32])),
        frames: None,
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let mut actor = RequestRaceFixture::with_input_failure(true);
    courier
        .hand_over(
            std::slice::from_ref(&message),
            message.id,
            session,
            &actor.handle,
            chat::runtime::CourierEntry::Prompt,
            Waits::PASS,
            false,
        )
        .unwrap();
    let delivered = registry
        .lock()
        .unwrap()
        .message(message.id)
        .unwrap()
        .unwrap();
    assert_eq!(delivered.state, State::Delivered);
    assert_eq!(delivered.to.session, Some(session));
    // A later idle actor must not receive a replacement prompt, even if
    // the first actor exited before its caller could observe provider I/O.
    let mut successor = RequestRaceFixture::new();
    courier
        .hand_over(
            std::slice::from_ref(&message),
            message.id,
            session,
            &successor.handle,
            chat::runtime::CourierEntry::Prompt,
            Waits::PASS,
            false,
        )
        .unwrap();
    assert_eq!(actor.prompt_count(), 1);
    assert_eq!(successor.prompt_count(), 0);
    actor.close();
    successor.close();
}

#[test]
fn retained_idle_uncertainty_keeps_the_courier_claim_and_explicit_refusal_requeues() {
    use crate::chat::runtime::{Handle as RuntimeHandle, RetainedInputOutcome};
    for outcome in [
        RetainedInputOutcome::Acknowledged(Err("provider refused idle input".into())),
        RetainedInputOutcome::Unknown("provider effect remains unknown".into()),
        RetainedInputOutcome::Unavailable,
        RetainedInputOutcome::Disconnected,
    ] {
        let refused = matches!(&outcome, RetainedInputOutcome::Acknowledged(Err(_)));
        let awaits_receipt = matches!(
            &outcome,
            RetainedInputOutcome::Unavailable | RetainedInputOutcome::Disconnected
        );
        let directory = tempfile::tempdir().unwrap();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let session = TerminalId::new();
        let message = Message {
            id: MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(Lineage(session)),
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "A courier input must not be regenerated after an uncertain effect".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        };
        registry.lock().unwrap().post_message(&message).unwrap();
        let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
        let courier = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Weak::new(),
            registry: registry.clone(),
            seal: Arc::new(Seal::new([9; 32])),
            frames: Some(frames.clone()),
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            replanned: Mutex::default(),
            yielding: Mutex::default(),
            readers: Mutex::default(),
            started_ms: 0,
            continuations: Default::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        let recognizer = frames.recognizer(&courier.0.seal, vec![session]);
        let prompt = prompt_item(FramedPrompt::batch([&message], 0).text);
        let stored = || {
            registry
                .lock()
                .unwrap()
                .message(message.id)
                .unwrap()
                .unwrap()
        };
        let (actor, answer) = RuntimeHandle::fixture_retained_input();
        let delivery_courier = courier.clone();
        let delivery_actor = actor.clone();
        let delivery_message = message.clone();
        let delivery = std::thread::spawn(move || {
            delivery_courier.hand_over(
                std::slice::from_ref(&delivery_message),
                delivery_message.id,
                session,
                &delivery_actor,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
        });
        // The proxy admitted the framed input after the courier
        // committed the claim and its delivery evidence.
        assert_eq!(answer(outcome), 1);
        delivery.join().unwrap().unwrap();
        assert_eq!(recognizer.recognized(&prompt).is_some(), !refused);
        let settled = stored();
        if refused {
            assert_eq!(settled.state, State::Pending);
            assert_eq!(settled.to.session, None);
            assert!(actor.pending_retained_inputs().is_empty());
            // A later positive receipt can deliver the same durable mail.
            let (retry_actor, answer) = RuntimeHandle::fixture_retained_input();
            let retry_courier = courier.clone();
            let retry_message = message.clone();
            let retry = std::thread::spawn(move || {
                retry_courier.hand_over(
                    std::slice::from_ref(&retry_message),
                    retry_message.id,
                    session,
                    &retry_actor,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
            });
            assert_eq!(answer(RetainedInputOutcome::Acknowledged(Ok(()))), 1);
            retry.join().unwrap().unwrap();
            assert_eq!(stored().state, State::Delivered);
        } else {
            assert_eq!(settled.state, State::Delivered);
            assert_eq!(settled.to.session, Some(session));
            let retained = actor.pending_retained_inputs();
            // Unknown is a received, terminal receipt. Connection
            // loss retains the envelope until replay yields a receipt.
            assert_eq!(retained.len(), usize::from(awaits_receipt));
            if let Some(envelope) = retained.first() {
                assert_eq!(envelope.sequence, 1);
            }
            // The real courier path must observe Delivered and return
            // before allocating any replacement input envelope.
            courier
                .hand_over(
                    std::slice::from_ref(&message),
                    message.id,
                    session,
                    &actor,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
                .unwrap();
            assert_eq!(stored(), settled);
            assert_eq!(actor.pending_retained_inputs(), retained);
        }
    }
}

#[test]
fn terminal_attention_requires_a_unique_live_provider_and_tracks_successor() {
    use crate::{
        agent::{ActivityState, Provider},
        agent_execution::directory::Surface,
    };
    let original = TerminalId::new();
    let successor = TerminalId::new();
    let lineage = Lineage(original);
    let heads = std::collections::BTreeMap::from([(lineage, MessageId::new())]);
    let lineages = std::collections::BTreeMap::from([(successor, lineage), (original, lineage)]);
    let none = BTreeSet::new();
    let terminal = (
        successor,
        Surface::Terminal,
        Some(Provider::Claude),
        ActivityState::Working,
    );
    let events = terminal_attention(&heads, &[terminal], &lineages, &none);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source_session(), Some(successor));
    assert_eq!(
        events[0].target,
        crate::notifications::Target::SessionInbox(lineage)
    );
    assert!(events[0].validate().is_ok());
    assert!(terminal_attention(&heads, &[], &lineages, &none).is_empty());
    assert!(
        terminal_attention(
            &heads,
            &[(
                successor,
                Surface::Chat,
                Some(Provider::Claude),
                ActivityState::Working
            )],
            &lineages,
            &none
        )
        .is_empty()
    );
    assert!(
        terminal_attention(
            &heads,
            &[(successor, Surface::Terminal, None, ActivityState::Working)],
            &lineages,
            &none
        )
        .is_empty()
    );
    assert!(
        terminal_attention(
            &heads,
            &[
                terminal,
                (
                    original,
                    Surface::Terminal,
                    Some(Provider::Claude),
                    ActivityState::Working
                )
            ],
            &lineages,
            &none
        )
        .is_empty()
    );
}

#[test]
fn a_working_agent_whose_hook_takes_its_messages_raises_no_inbox_alert() {
    use crate::{
        agent::{ActivityState, Provider},
        agent_execution::directory::Surface,
    };
    let id = TerminalId::new();
    let heads = std::collections::BTreeMap::from([(Lineage(id), MessageId::new())]);
    let hooked = BTreeSet::from([id]);
    let alerts = |state| {
        terminal_attention(
            &heads,
            &[(id, Surface::Terminal, Some(Provider::Antigravity), state)],
            &Default::default(),
            &hooked,
        )
        .len()
    };
    assert_eq!(alerts(ActivityState::Working), 0);
    // Idle, its hook has no step to take them into.
    assert_eq!(alerts(ActivityState::Idle), 1);
    assert_eq!(alerts(ActivityState::Unknown), 1);
}

#[test]
fn courier_survives_prune_and_delivery_panics_and_stops() {
    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    let handle = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        )),
        seal: Arc::new(Seal::new([7; 32])),
        frames: None,
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let owner = handle.clone();
    let (reported, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut deliveries = 0;
        owner.run_with(
            || panic!("injected pruning failure"),
            |host| {
                deliveries += 1;
                if deliveries == 1 {
                    owner.wake();
                    let _guard = host.lock().unwrap();
                    let _reentrant = host.lock().unwrap();
                    unreachable!();
                }
                // The guard from the failed attempt has unwound.
                let _guard = host.lock().unwrap();
                owner.0.state.lock().unwrap().stopped = true;
                owner.0.wait.wake();
                reported.send(deliveries).unwrap();
                Ok(None)
            },
        );
    });
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    thread.join().unwrap();
}

#[test]
fn courier_uses_real_deadlines_and_retries_only_failures() {
    let prune_in = Duration::from_secs(1800);
    let now = 1_000_000;
    assert_eq!(courier_deadline(&Ok(None), now, prune_in), now + 1_800_000);
    assert_eq!(
        courier_deadline(&Err("no".into()), now, prune_in),
        now + RETRY.as_millis() as u64
    );
    assert_eq!(
        courier_deadline(&Ok(Some(now - 5)), now, prune_in),
        now + 50,
        "a past deadline must not spin"
    );
    assert_eq!(
        courier_deadline(&Ok(Some(now + 3_000)), now, prune_in),
        now + 3_000
    );
    assert_eq!(
        courier_deadline(&Ok(Some(now + 300_000)), now, prune_in),
        now + 300_000,
        "a far deadline needs no recheck"
    );
    assert_eq!(
        courier_deadline(&Ok(Some(now + 3_600_000)), now, prune_in),
        now + 1_800_000
    );
}

#[test]
fn an_edge_after_a_pass_begins_ends_the_next_wait() {
    // Linux falls back to the condition variable when it cannot create
    // the descriptors, so both must hold the same contract there.
    #[cfg(target_os = "linux")]
    let waits = [wait::Wait::new(), wait::Wait::portable()];
    #[cfg(not(target_os = "linux"))]
    let waits = [wait::Wait::new()];
    for wait in waits {
        wait.wake();
        wait.begin_pass();
        // The edge before the pass began was consumed by it.
        let start = Instant::now();
        wait.until(super::super::now() + 50).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(40));
        wait.begin_pass();
        wait.wake();
        let start = Instant::now();
        wait.until(super::super::now() + 60_000).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        // The fallback wait without a deadline timer ends on an edge too.
        wait.begin_pass();
        let start = Instant::now();
        wait.edge_within(Duration::from_millis(50)).unwrap();
        assert!(start.elapsed() >= Duration::from_millis(40));
        wait.wake();
        let start = Instant::now();
        wait.edge_within(Duration::from_secs(60)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

#[test]
fn atomic_account_cache_replacement_wakes_the_courier() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let handle = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        host: Weak::new(),
        registry: Arc::new(Mutex::new(
            crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap(),
        )),
        seal: Arc::new(Seal::new([7; 32])),
        frames: None,
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        update_runtime: None,
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let account = root.join("account-usage.json");
    std::fs::write(&account, "initial fixture").unwrap();
    let mut watched = account_watch::AccountWatch::for_files(vec![account.clone()].into());
    assert!(watched.refresh(&handle));
    let sibling = root.join("replacement.json");
    std::fs::write(&sibling, "fixture replacement").unwrap();
    // Private reads of the account registry repeat its chmod.
    std::fs::set_permissions(&account, std::fs::metadata(&account).unwrap().permissions()).unwrap();
    let deadline = super::super::now() + 50;
    handle.0.wait.until(deadline).unwrap();
    assert!(
        super::super::now() >= deadline,
        "a metadata change woke the courier"
    );

    let _busy = handle.0.state.lock().unwrap();
    std::fs::rename(sibling, account).unwrap();
    let deadline = super::super::now() + 5_000;
    handle.0.wait.until(deadline).unwrap();
    assert!(
        super::super::now() < deadline,
        "the watcher waited for courier state"
    );
}

#[test]
fn pending_mail_for_an_offline_lineage_needs_no_retry() {
    let temporary = tempfile::tempdir().unwrap();
    let mut model =
        crate::host::model::Registry::at(&temporary.path().join("model.sqlite3")).unwrap();
    model
        .post_message(&Message {
            id: MessageId::new(),
            to: Party {
                lineage: Some(Lineage(TerminalId::new())),
                session: None,
                title: None,
                device: None,
            },
            from: Party {
                lineage: None,
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Read when you return".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        })
        .unwrap();
    let host = crate::host::service::test_host();
    host.lock().unwrap().install_model(model);
    let courier = Courier::start(&host).unwrap();
    courier.wait_for_scan(0);
    assert_eq!(courier.handle.deliver(&host, true).unwrap(), None);
}

/// Mail for one that is away is left out of each pass, so what brings the
/// recipient back has to have the courier look at it again. Nothing else would
/// for as long as the mail is kept.
#[test]
fn mail_is_given_as_soon_as_its_recipient_is_back() {
    let fixture = Delivering::new(&["Read when you return"]);
    fixture
        .host
        .services()
        .set_execution_registry(Some(fixture.registry.clone()));
    let away = fixture
        .host
        .lock()
        .unwrap()
        .chats
        .remove(&fixture.session)
        .unwrap();
    let courier = fixture.courier.clone();
    let (reported, passes) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        courier.run_with(
            || Ok(()),
            |host| {
                let due = courier.deliver(host, true)?;
                reported.send(due).unwrap();
                Ok(due)
            },
        );
    });
    let first = passes.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first, None, "only an edge may bring the next pass");
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    {
        let mut state = fixture.host.lock().unwrap();
        state.chats.insert(fixture.session, away);
        state.chat_added(fixture.session);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    // Mail counts as delivered before its prompt is with the provider, which
    // the pass waits for.
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        passes
            .recv_timeout(left)
            .expect("the courier slept through its recipient's return");
        if fixture.states() == fixture.all(State::Delivered) {
            break;
        }
    }
    assert_eq!(fixture.actor.prompt_texts().len(), 1);
    fixture.courier.0.state.lock().unwrap().stopped = true;
    fixture.courier.0.wait.wake();
    thread.join().unwrap();
}

#[test]
fn empty_courier_waits_for_an_event_instead_of_the_fallback_tick() {
    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    let handle = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        )),
        seal: Arc::new(Seal::new([7; 32])),
        frames: None,
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let wake = handle.clone();
    let (reported, received) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut deliveries = 0;
        handle.run_with(
            || Ok(()),
            |_| {
                deliveries += 1;
                reported.send(deliveries).unwrap();
                if deliveries == 2 {
                    handle.0.state.lock().unwrap().stopped = true;
                    handle.0.wait.wake();
                }
                Ok(None)
            },
        );
    });
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 1);
    assert!(
        received.recv_timeout(Duration::from_millis(100)).is_err(),
        "an empty courier must not create a periodic wake"
    );
    wake.wake();
    assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), 2);
    thread.join().unwrap();
}

/// A courier over a test host listing one live conversation, on a real
/// actor, with messages from the person waiting for it.
struct Delivering {
    courier: Handle,
    host: SharedHost,
    registry: SharedRegistry,
    session: TerminalId,
    actor: crate::chat::runtime::courier_tests::RequestRaceFixture,
    messages: Vec<Message>,
    _directory: tempfile::TempDir,
}

#[test]
fn compaction_waits_behind_person_input_and_coalesces_queued_requests() {
    use crate::agent_execution::{Compaction, CompactionState, Operation, Reply};
    let fixture = Delivering::new(&[]);
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
    }
    let target = fixture.session.to_string();
    let operation = || Operation::Compact(target[..8].into());
    let compact = |authority| super::super::process(&fixture.host, authority, operation());
    assert!(compact(Authority::session("invalid".into())).is_err());

    let Reply::Sessions(sessions) = super::super::process(
        &fixture.host,
        Authority::default(),
        Operation::Sessions(Scope::All),
    )
    .unwrap() else {
        panic!("expected sessions")
    };
    let context = sessions.sessions[0].context.unwrap();
    assert_eq!(context.tokens, 42_000);
    assert_eq!(context.budget, Some(168_000));
    assert_eq!(context.used_fraction(), Some(0.25));

    let expect = |state| {
        Reply::Compact(Compaction {
            session: fixture.session,
            state,
        })
    };
    let pass = || {
        fixture
            .courier
            .deliver_compactions(&fixture.host, &BTreeMap::new())
    };
    assert_eq!(
        compact(Authority::default()).unwrap(),
        expect(CompactionState::Submitted)
    );
    fixture.actor.finish_compaction();

    fixture.actor.set_persons_queue(true);
    for _ in 0..2 {
        assert_eq!(
            compact(Authority::default()).unwrap(),
            expect(CompactionState::Queued)
        );
    }
    pass();
    assert_eq!(fixture.actor.compaction_count(), 1);
    fixture.actor.set_persons_queue(false);
    pass();
    pass();
    assert_eq!(fixture.actor.compaction_count(), 2);
    assert_eq!(fixture.actor.prompt_count(), 0);
}

#[test]
fn tracked_compaction_preserves_the_receipt_across_busy_delivery() {
    use crate::agent_execution::{CompactionState, Operation, Reply};
    let fixture = Delivering::new(&[]);
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
    }
    let request = |operation| {
        let Reply::TrackedCompaction(result) =
            super::super::process(&fixture.host, Authority::default(), operation).unwrap()
        else {
            panic!("expected a tracked receipt");
        };
        assert_eq!(result.compaction.session, fixture.session);
        result
    };
    fixture
        .actor
        .handle
        .command(crate::chat::Command::SetModel {
            model: "busy".into(),
            reasoning: None,
        })
        .unwrap();
    let target = || Operation::CompactTracked(fixture.session.to_string());
    let queued = request(target());
    assert_eq!(queued.compaction.state, CompactionState::Queued);
    assert_eq!(request(target()), queued);
    let status = || {
        request(Operation::CompactionStatus(queued.request.unwrap()))
            .compaction
            .state
    };
    assert_eq!(status(), CompactionState::Queued);
    fixture
        .actor
        .handle
        .command(crate::chat::Command::Interrupt)
        .unwrap();
    fixture
        .courier
        .deliver_compactions(&fixture.host, &BTreeMap::new());
    assert_eq!(status(), CompactionState::Submitted);
    fixture.actor.finish_compaction();
    assert_eq!(status(), CompactionState::Completed);
    assert_eq!(fixture.actor.compaction_count(), 1);
}

#[test]
fn compaction_queue_never_transfers_to_a_replacement_actor() {
    use crate::agent_execution::{Compaction, CompactionState, Operation, Reply};
    use crate::chat::runtime::courier_tests::RequestRaceFixture;
    let fixture = Delivering::new(&[]);
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
    }
    let compact = || {
        super::super::process(
            &fixture.host,
            Authority::default(),
            Operation::Compact(fixture.session.to_string()),
        )
        .unwrap()
    };
    let expect = |state| {
        Reply::Compact(Compaction {
            session: fixture.session,
            state,
        })
    };
    fixture.actor.set_persons_queue(true);
    assert_eq!(compact(), expect(CompactionState::Queued));

    let replacement = RequestRaceFixture::without_compaction();
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get_mut(&fixture.session)
        .unwrap()
        .set_handle_for_test(replacement.handle.clone());
    fixture
        .courier
        .deliver_compactions(&fixture.host, &BTreeMap::new());
    assert_eq!(compact(), expect(CompactionState::Unsupported));
    assert_eq!(replacement.compaction_count(), 0);
    assert_eq!(fixture.actor.compaction_count(), 0);
}

/// The daemon ends only once nothing holds a chat it replaced, and its
/// services keep the courier's handle until then.
#[test]
fn a_stopped_courier_lets_go_of_a_replaced_chat_with_a_queued_compaction() {
    use crate::agent_execution::{Compaction, CompactionState, Operation, Reply};
    use crate::chat::runtime::courier_tests::RequestRaceFixture;
    let Delivering {
        courier: kept,
        host,
        registry,
        session,
        actor,
        _directory,
        ..
    } = Delivering::new(&[]);
    host.lock()
        .unwrap()
        .services
        .set_execution_registry(Some(registry));
    let compact = || {
        let operation = Operation::Compact(session.to_string());
        super::super::process(&host, Authority::default(), operation)
    };
    let courier = Courier {
        handle: kept.clone(),
        thread: None,
    };
    actor.set_persons_queue(true);
    let queued = Reply::Compact(Compaction {
        session,
        state: CompactionState::Queued,
    });
    assert_eq!(compact().unwrap(), queued);

    let replaced = actor.handle.compaction_owner();
    let successor = RequestRaceFixture::new();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&session)
        .unwrap()
        .set_handle_for_test(successor.handle.clone());
    drop(actor);
    assert!(kept.has_pending_compaction(session));
    assert!(
        replaced.upgrade().is_some(),
        "its compaction still holds it"
    );
    drop(courier);
    assert!(replaced.upgrade().is_none());

    // Nor does a request that comes later hold one that nothing will compact.
    assert!(compact().is_err());
    assert!(!kept.has_pending_compaction(session));
}

impl Delivering {
    /// `bodies` are written oldest first.
    fn new(bodies: &[&str]) -> Self {
        Self::with(
            bodies,
            crate::chat::runtime::courier_tests::RequestRaceFixture::new(),
        )
    }

    /// As [`Self::new`], for the conversation `actor` hosts.
    fn with(
        bodies: &[&str],
        actor: crate::chat::runtime::courier_tests::RequestRaceFixture,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let host = crate::host::service::test_host();
        let registry = Arc::new(Mutex::new(
            crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap(),
        ));
        let session = TerminalId::new();
        let mut recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        host.lock().unwrap().chats.insert(session, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = crate::chat::Session {
                id: session,
                proof: None,
                terminal: None,
                native_continuity: Default::default(),
                owned_codex_listener: None,
                launch: crate::chat::Launch {
                    provider: crate::agent::Provider::Omp,
                    recipe,
                    session_id: None,
                    draft_model: None,
                },
            };
            let __handle = actor.handle.clone();
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::from([(1, true)]),
                Default::default(),
            );
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
        let created = super::super::now() - 1_000;
        let messages: Vec<Message> = bodies
            .iter()
            .enumerate()
            .map(|(index, body)| Message {
                id: MessageId::new(),
                from: Party::user(),
                to: Party {
                    lineage: Some(Lineage(session)),
                    session: None,
                    title: None,
                    device: None,
                },
                reply_to: None,
                body: (*body).into(),
                wait_until_ms: None,
                state: State::Pending,
                created_ms: created + index as u64,
            })
            .collect();
        // Posted newest first: when each was written decides the order.
        for message in messages.iter().rev() {
            registry.lock().unwrap().post_message(message).unwrap();
        }
        let frames = Arc::new(registry.lock().unwrap().open_delivered_frames().unwrap());
        let courier = Handle(Arc::new(Inner {
            claim_epoch: uuid::Uuid::new_v4(),
            update_runtime: None,
            host: Arc::downgrade(&host),
            registry: registry.clone(),
            seal: Arc::new(Seal::new([7; 32])),
            frames: Some(frames),
            state: Mutex::default(),
            wait: wait::Wait::new(),
            devices: Default::default(),
            limits: Mutex::default(),
            replanned: Mutex::default(),
            yielding: Mutex::default(),
            readers: Mutex::default(),
            started_ms: 0,
            continuations: Default::default(),
            scanned_generation: Mutex::new(None),
            scanned: Condvar::new(),
            answering: Default::default(),
        }));
        // As the daemon publishes its courier before the first pass. Without
        // one, a pass goes by the update locks of the user's runtime
        // directory, which every other test there shares, and gives nothing
        // while one of them is held.
        host.services().set_mailbox(Some(courier.clone()));
        Self {
            courier,
            host,
            registry,
            session,
            actor,
            messages,
            _directory: directory,
        }
    }

    /// Has the daemon keep its record of its chats, which is written until
    /// the returned value is dropped.
    fn records_chats(&self) -> crate::host::unfinished::Writer {
        let path = self._directory.path().join("chats.sqlite3");
        let (chats, writer) = crate::host::unfinished::Handle::at(&path).unwrap();
        self.host.services().set_unfinished(Some(chats));
        writer
    }

    /// One of the courier's passes over the messages, as `deliver` makes;
    /// when it must look again.
    fn pass(&self) -> Option<u64> {
        self.courier.forget_yields(&self.host);
        self.courier
            .deliver_messages(&self.host, &BTreeMap::new())
            .unwrap()
            .0
    }

    fn states(&self) -> Vec<(State, Option<TerminalId>)> {
        let registry = self.registry.lock().unwrap();
        self.messages
            .iter()
            .map(|message| {
                let stored = registry.message(message.id).unwrap().unwrap();
                (stored.state, stored.to.session)
            })
            .collect()
    }

    fn block_claim_release(&self, id: MessageId) -> rusqlite::Connection {
        let fault = rusqlite::Connection::open(self.registry.lock().unwrap().path()).unwrap();
        fault
            .execute_batch(&format!(
                "CREATE TRIGGER fail_claim_release BEFORE UPDATE OF state ON messages
                     WHEN OLD.state = 'delivered' AND NEW.state = 'pending' AND OLD.id = '{id}'
                     BEGIN SELECT RAISE(ABORT, 'fixture claim release unavailable'); END;"
            ))
            .unwrap();
        fault
    }

    fn all(&self, state: State) -> Vec<(State, Option<TerminalId>)> {
        let session = (state == State::Delivered).then_some(self.session);
        vec![(state, session); self.messages.len()]
    }

    /// Has a window declare it holds the person's follow-ups, or not.
    fn hold_followups(&self, held: bool) {
        if held {
            self.host.held_followups().set_held(self.session, 1, true);
        } else {
            self.host.held_followups().clear_chat(self.session);
        }
    }

    fn assert_batch(&self) {
        let received = self.actor.prompt_texts();
        let prompt = FramedPrompt::batch(&self.messages, 0);
        assert_eq!(received, [prompt.text]);
        let item = prompt_item(received.into_iter().next().unwrap());
        let frames = self.courier.0.frames.as_ref().unwrap();
        let seal = &self.courier.0.seal;
        assert!(matches!(
            frames
                .recognizer(seal, vec![self.session])
                .recognized(&item)
                .unwrap()
                .content,
            chat::ItemContent::Delivery {
                kind: chat::DeliveryKind::Message,
                ..
            }
        ));
        assert!(
            frames
                .recognizer(seal, vec![TerminalId::new()])
                .recognized(&item)
                .is_none(),
            "a verbatim copy in another conversation carries no attribution"
        );
    }
}

#[test]
fn every_waiting_message_reaches_the_conversation_in_one_prompt_in_order() {
    let mut fixture = Delivering::new(&["First", "Second", "Third"]);
    assert_eq!(fixture.pass(), None);
    fixture.assert_batch();
    // Each settles on its own, as the recipient reading it would.
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    // Nothing is given twice.
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 1);
    fixture.actor.close();
}

#[test]
fn candidate_feedback_follows_the_resumed_author_as_user_text_once() {
    use super::super::candidates::FeedbackText;
    use crate::candidates::{Author, FeedbackDelivery};
    let mut fixture = Delivering::new(&[]);
    let author = Author {
        session: fixture.session,
        lineage: Lineage(fixture.session),
        channel: None,
        transcript_item: None,
        identity: None,
    };
    let successor = TerminalId::new();
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
    }
    drop(
        fixture
            .registry
            .lock()
            .unwrap()
            .succeed(successor, fixture.session, None, |_| false)
            .unwrap(),
    );
    let id = uuid::Uuid::new_v4();
    let text = "Please simplify this.\n\nCandidate d5823; src/lib.rs:4";
    let feedback = FeedbackText::plain(text);
    let send =
        || super::super::candidates::deliver_author(&fixture.host, &author, None, id, &feedback);
    let message = MessageId::from_uuid(id);
    assert_eq!(send().unwrap(), FeedbackDelivery::Sent { message });
    // The author's conversation resumes in a new session, as a daemon
    // restart reopens it, before the courier hands the feedback over.
    let move_author = |from, to| {
        let mut state = fixture.host.lock().unwrap();
        let mut record = state.chats.remove(&from).unwrap();
        record.with_session_mut(|session| session.id = to);
        state.chats.insert(to, record);
    };
    move_author(fixture.session, successor);
    assert_eq!(
        super::super::candidates::live_author(&fixture.host, &author),
        Some(successor)
    );
    fixture.pass();
    assert_eq!(fixture.actor.prompt_texts(), [text]);
    // A retry of the same feedback is recognized and gives no second prompt.
    assert_eq!(send().unwrap(), FeedbackDelivery::Sent { message });
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 1);
    // With no live session in the author's lineage, feedback is refused
    // rather than left waiting for a conversation that may never return.
    let record = fixture
        .host
        .lock()
        .unwrap()
        .chats
        .remove(&successor)
        .unwrap();
    assert_eq!(
        super::super::candidates::live_author(&fixture.host, &author),
        None
    );
    let new_feedback = super::super::candidates::deliver_author(
        &fixture.host,
        &author,
        None,
        uuid::Uuid::new_v4(),
        &FeedbackText::plain("Another comment"),
    );
    assert!(new_feedback.unwrap_err().contains("session has stopped"));
    fixture.host.lock().unwrap().chats.insert(successor, record);
    fixture.actor.close();
}

#[test]
fn a_running_turn_its_agent_takes_messages_into_has_them_steered_in() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture.actor.set_state("busy");
    // An agent that cannot be steered hears from them after its turn.
    assert_eq!(fixture.pass(), None);
    assert!(fixture.actor.steered_texts().is_empty());
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    fixture.actor.set_state("steerable");
    assert_eq!(fixture.pass(), None);
    // A pass hands the steer over without waiting for its answer.
    await_answers(&fixture);
    let steered = fixture.actor.steered_texts();
    assert_eq!(steered, [FramedPrompt::batch(&fixture.messages, 0).text]);
    assert_eq!(fixture.actor.prompt_count(), 0, "no turn of its own");
    // Attributed to its sender, as a message given between turns is.
    let frames = fixture.courier.0.frames.as_ref().unwrap();
    assert!(matches!(
        frames
            .recognizer(&fixture.courier.0.seal, vec![fixture.session])
            .recognized(&prompt_item(steered[0].clone()))
            .unwrap()
            .content,
        chat::ItemContent::Delivery {
            kind: chat::DeliveryKind::Message,
            ..
        }
    ));
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.pass();
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1, "nothing twice");
    fixture.actor.close();
}

/// What cagents itself says is never put into a running turn, alone or with
/// a message that is, and holds back no message written after it.
#[test]
fn a_message_from_cagents_waits_for_the_turn_to_end() {
    for older in [false, true] {
        a_message_from_cagents_waits(older);
    }
}

fn a_message_from_cagents_waits(older: bool) {
    let mut fixture = Delivering::new(&["First"]);
    let _chats = fixture.records_chats();
    let told = Message {
        id: MessageId::new(),
        from: Party::cagents(),
        body: "Pull request #7 conflicts with main".into(),
        created_ms: if older {
            fixture.messages[0].created_ms - 1
        } else {
            fixture.messages[0].created_ms + 1
        },
        ..fixture.messages[0].clone()
    };
    let registry = fixture.registry.clone();
    // Kept once, however often it is posted again after a restart.
    for _ in 0..2 {
        registry.lock().unwrap().keep_message_once(&told).unwrap();
    }
    let state = || {
        registry
            .lock()
            .unwrap()
            .message(told.id)
            .unwrap()
            .unwrap()
            .state
    };
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steerable");
    fixture.pass();
    await_answers(&fixture);
    assert_eq!(
        fixture.actor.steered_texts(),
        [FramedPrompt::batch(&fixture.messages, 0).text]
    );
    assert_eq!(state(), State::Pending);
    fixture.pass();
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1);

    fixture.actor.settle();
    fixture.pass();
    assert_eq!(
        fixture.actor.prompt_texts(),
        [FramedPrompt::batch([&told], 0).text]
    );
    assert_eq!(state(), State::Delivered);
    fixture.actor.close();
}

/// The person stopped the conversation: what cagents itself wrote to it stays
/// unsaid, whether it waited then or came later, and another's message that
/// sets it to work again takes nothing of cagents' along.
#[test]
fn a_stopped_conversation_hears_nothing_from_cagents() {
    let mut fixture = Delivering::new(&["First"]);
    let _chats = fixture.records_chats();
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
    }
    let says = |after: u64| {
        let message = Message {
            id: MessageId::new(),
            from: Party::cagents(),
            body: "Pull request #7 conflicts with main".into(),
            created_ms: fixture.messages[0].created_ms + after,
            ..fixture.messages[0].clone()
        };
        let mut registry = fixture.registry.lock().unwrap();
        registry.keep_message_once(&message).unwrap();
        message.id
    };
    let state = |id| {
        let registry = fixture.registry.lock().unwrap();
        registry.message(id).unwrap().unwrap().state
    };
    let before = says(1);
    super::super::continuation::interrupted(&fixture.host, fixture.session);
    assert_eq!(state(before), State::Read);
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    let after = says(2);
    fixture.pass();
    assert_eq!(state(after), State::Read);
    fixture.assert_batch();
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 1);
    fixture.actor.close();
}

/// What cagents says shows as cagents' own, so it shares no prompt with what
/// another conversation wrote.
#[test]
fn what_cagents_says_goes_in_a_prompt_of_its_own() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    let _chats = fixture.records_chats();
    let message = Message {
        id: MessageId::new(),
        from: Party::cagents(),
        body: "News of agents you started".into(),
        created_ms: fixture.messages[0].created_ms + 1,
        ..fixture.messages[0].clone()
    };
    {
        let mut registry = fixture.registry.lock().unwrap();
        registry.keep_message_once(&message).unwrap();
    }
    fixture.pass();
    fixture.assert_batch();
    fixture.actor.settle();
    fixture.pass();
    assert_eq!(
        fixture.actor.prompt_texts()[1..],
        [FramedPrompt::batch([&message], 0).text]
    );
    fixture.actor.close();
}

/// Counts a thread that waits for a steer's answer while it lives.
pub(super) struct Answering(Arc<std::sync::atomic::AtomicUsize>);

impl Answering {
    pub(super) fn new(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(count.clone())
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Waits until no thread waits for a steer's answer any more.
fn await_answers(fixture: &Delivering) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture
        .courier
        .0
        .answering
        .load(std::sync::atomic::Ordering::Acquire)
        > 0
    {
        assert!(Instant::now() < deadline, "an answer is still awaited");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_steer_refused_after_the_courier_stopped_waiting_is_delivered_after_the_turn() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture.actor.set_state("busy");
    // A stalled provider holds its answer to the steer.
    fixture.actor.set_state("steer-late");
    let started = Instant::now();
    assert_eq!(fixture.pass(), None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the courier does not hold other deliveries for the answer"
    );
    // Given, perhaps taken: nobody else is given them meanwhile.
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 0);

    // The provider refuses it at last: they wait for the turn's end.
    fixture.actor.set_state("refuse-steer");
    await_answers(&fixture);
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    assert!(fixture.actor.steered_texts().is_empty());
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 0);
    fixture.actor.settle();
    fixture.pass();
    fixture.assert_batch();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 1, "once");
    fixture.actor.close();
}

#[test]
fn an_immediate_refusal_is_released_after_registry_writes_recover() {
    refused_messages_recover(false);
}

#[test]
fn a_late_refusal_is_released_after_registry_writes_recover_with_an_inbox_receipt() {
    refused_messages_recover(true);
}

fn refused_messages_recover(late: bool) {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture
        .host
        .services()
        .set_execution_registry(Some(fixture.registry.clone()));
    let fault = fixture.block_claim_release(fixture.messages[1].id);

    if late {
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-late");
        fixture.pass();
        fixture.actor.set_state("refuse-steer");
        await_answers(&fixture);
    } else {
        // A person's prompt was queued between selection and hand-over.
        fixture.actor.set_persons_queue(true);
        let (handed, claimed) = fixture
            .courier
            .hand_over(
                &fixture.messages,
                fixture.messages[0].id,
                fixture.session,
                &fixture.actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap();
        assert!(claimed && matches!(handed, HandOver::Waits));
    }
    let partly_released = [
        (State::Pending, None),
        (State::Delivered, Some(fixture.session)),
    ];
    assert_eq!(fixture.states(), partly_released);
    let retry_at = fixture
        .courier
        .deliver(&fixture.host, true)
        .unwrap()
        .expect("the blocked message still needs a retry");
    fixture.courier.retry_claim_settlements(retry_at);
    assert_eq!(fixture.states(), partly_released);

    if late {
        // The inbox can settle the message whose claim still exists.
        fixture
            .registry
            .lock()
            .unwrap()
            .acknowledge_messages(
                Some(Lineage(fixture.session)),
                Some(fixture.session),
                &Receipt {
                    ids: vec![fixture.messages[1].id],
                },
                super::super::now(),
            )
            .unwrap();
        fixture.actor.settle();
    } else {
        fixture.actor.set_persons_queue(false);
    }
    fault
        .execute_batch("DROP TRIGGER fail_claim_release")
        .unwrap();
    let retry_at = fixture
        .courier
        .deferred_deadline(super::super::now())
        .unwrap();
    fixture.courier.retry_claim_settlements(retry_at);
    assert_eq!(fixture.courier.deliver(&fixture.host, true).unwrap(), None);
    fixture.pass();

    let (expected_states, expected_messages) = if late {
        (
            vec![
                (State::Delivered, Some(fixture.session)),
                (State::Read, Some(fixture.session)),
            ],
            &fixture.messages[..1],
        )
    } else {
        (fixture.all(State::Delivered), fixture.messages.as_slice())
    };
    assert_eq!(fixture.states(), expected_states);
    assert!(fixture.actor.steered_texts().is_empty());
    assert_eq!(
        fixture.actor.prompt_texts(),
        [FramedPrompt::batch(expected_messages, 0).text],
    );
    fixture.actor.close();
}

#[test]
fn a_failed_release_does_not_hold_other_refused_claims() {
    let fixture = Delivering::new(&["Blocked", "Recoverable"]);
    let _fault = fixture.block_claim_release(fixture.messages[0].id);
    let claims: Vec<_> = {
        let mut registry = fixture.registry.lock().unwrap();
        fixture
            .messages
            .iter()
            .map(|message| ClaimSettlement {
                claim: registry
                    .deliver_messages(
                        &[message.id],
                        fixture.session,
                        super::super::now(),
                        fixture.courier.0.claim_epoch,
                    )
                    .unwrap(),
                outcome: ClaimOutcome::ReturnPending,
            })
            .collect()
    };
    let now = super::super::now();
    fixture.courier.queue_claim_retries(claims, false, now);
    fixture.courier.retry_claim_settlements(now);
    assert!(fixture.courier.deferred_deadline(now).is_some());
    assert_eq!(
        fixture.states(),
        [
            (State::Delivered, Some(fixture.session)),
            (State::Pending, None)
        ],
    );
}

#[test]
fn a_failed_immediate_release_does_not_stop_the_delivery_pass() {
    let mut first = Delivering::new(&["Refused"]);
    let mut second = Delivering::new(&["Delivered"]);
    let chat = second
        .host
        .lock()
        .unwrap()
        .chats
        .remove(&second.session)
        .unwrap();
    first
        .host
        .lock()
        .unwrap()
        .chats
        .insert(second.session, chat);
    second.messages[0].created_ms = first.messages[0].created_ms + 1;
    first
        .registry
        .lock()
        .unwrap()
        .post_message(&second.messages[0])
        .unwrap();
    let _fault = first.block_claim_release(first.messages[0].id);

    first.actor.begin_request();
    std::thread::scope(|scope| {
        let courier = first.courier.clone();
        let host = first.host.clone();
        let pass = scope.spawn(move || courier.deliver_messages(&host, &BTreeMap::new()));
        first.actor.wait_for_queued_prompt();
        first.actor.release_request();
        pass.join().unwrap().unwrap();
    });
    assert_eq!(first.actor.prompt_count(), 0);
    assert_eq!(first.states(), first.all(State::Delivered));
    assert!(
        first
            .courier
            .deferred_deadline(super::super::now())
            .is_some()
    );
    assert_eq!(
        second.actor.prompt_texts(),
        [FramedPrompt::batch(&second.messages, 0).text]
    );
    first.actor.close();
    second.actor.close();
}

#[test]
fn an_accepted_delivery_survives_a_busy_confirmation_write() {
    let fixture = Delivering::new(&["Accepted"]);
    let claim = fixture
        .registry
        .lock()
        .unwrap()
        .deliver_messages(
            &[fixture.messages[0].id],
            fixture.session,
            super::super::now(),
            fixture.courier.0.claim_epoch,
        )
        .unwrap();
    let mut rival = rusqlite::Connection::open(fixture.registry.lock().unwrap().path()).unwrap();
    let writer = rival
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(matches!(
        answered(
            Ok(()),
            &fixture.registry,
            Some(&fixture.courier),
            claim,
            |_| Vec::new(),
            || false
        ),
        HandOver::Given
    ));
    let due = fixture
        .courier
        .deferred_deadline(super::super::now())
        .unwrap();
    writer.commit().unwrap();
    fixture.courier.retry_claim_settlements(due);
    assert_eq!(fixture.courier.deferred_deadline(due), None);

    fixture
        .registry
        .lock()
        .unwrap()
        .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
        .unwrap();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
}

/// A service stopped after a chat took a message and before it noted that, so
/// the next one gives the chat that message again, together with a new one.
#[test]
fn a_message_the_chat_already_has_stays_delivered_and_the_others_go_back() {
    let fixture = Delivering::new(&["Had", "New"]);
    let claim = |ids: &[MessageId]| {
        fixture
            .registry
            .lock()
            .unwrap()
            .deliver_messages(
                ids,
                fixture.session,
                super::super::now(),
                fixture.courier.0.claim_epoch,
            )
            .unwrap()
    };
    let ids = [fixture.messages[0].id, fixture.messages[1].id];
    let refused = || Err(Rejection::Refused(chat::runtime::ALREADY_TAKEN.into()));
    let edges = || fixture.courier.0.state.lock().unwrap().generation;
    let before = edges();
    let handed = answered(
        refused(),
        &fixture.registry,
        Some(&fixture.courier),
        claim(&ids),
        |_| vec![ids[0]],
        || false,
    );
    assert!(matches!(handed, HandOver::Waits));
    assert_ne!(edges(), before, "the new message goes at once");
    let states: Vec<State> = fixture
        .states()
        .into_iter()
        .map(|(state, _)| state)
        .collect();
    assert_eq!(states, [State::Delivered, State::Pending]);

    let handed = answered(
        refused(),
        &fixture.registry,
        Some(&fixture.courier),
        claim(&ids),
        |claimed| {
            assert_eq!(
                claimed.ids,
                ids[1..],
                "a settled message isn't claimed again"
            );
            claimed.ids.clone()
        },
        || false,
    );
    assert!(matches!(handed, HandOver::Given));
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
}

#[test]
fn an_accepted_handover_does_not_wait_for_the_registry_lock() {
    let fixture = Delivering::new(&["Accepted"]);
    let mut registry = fixture.registry.lock().unwrap();
    let claim = registry
        .deliver_messages(
            &[fixture.messages[0].id],
            fixture.session,
            super::super::now(),
            fixture.courier.0.claim_epoch,
        )
        .unwrap();
    let reply = std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let fixture = &fixture;
        scope.spawn(move || {
            let handed = answered(
                Ok(()),
                &fixture.registry,
                Some(&fixture.courier),
                claim,
                |_| Vec::new(),
                || false,
            );
            let _ = send.send(handed);
        });
        let reply = receive.recv_timeout(Duration::from_secs(5));
        drop(registry);
        reply
    });
    assert!(matches!(reply.unwrap(), HandOver::Given));
    let due = fixture
        .courier
        .deferred_deadline(super::super::now())
        .unwrap();
    fixture.courier.retry_claim_settlements(due);
    assert_eq!(fixture.courier.deferred_deadline(due), None);
    fixture
        .registry
        .lock()
        .unwrap()
        .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
        .unwrap();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
}

#[test]
fn a_courier_that_stops_settles_what_a_conversation_took() {
    assert_settled_at_the_end(|fixture| {
        fixture.courier.0.state.lock().unwrap().stopped = true;
    });
}

#[test]
fn a_courier_whose_host_is_gone_settles_what_a_conversation_took() {
    assert_settled_at_the_end(|fixture| {
        fixture.host = crate::host::service::test_host();
        assert!(fixture.courier.0.host.upgrade().is_none());
    });
}

/// The courier saves what a conversation took also where `end` ends it before
/// storage that was busy is asked again.
fn assert_settled_at_the_end(end: impl FnOnce(&mut Delivering)) {
    let mut fixture = Delivering::new(&["Accepted"]);
    let now = super::super::now();
    let claim = fixture
        .registry
        .lock()
        .unwrap()
        .deliver_messages(
            &[fixture.messages[0].id],
            fixture.session,
            now,
            fixture.courier.0.claim_epoch,
        )
        .unwrap();
    let settlement = ClaimSettlement {
        claim,
        outcome: ClaimOutcome::KeepDelivered,
    };
    fixture
        .courier
        .queue_claim_retries([settlement], true, now + 60_000);
    end(&mut fixture);
    fixture.courier.run_with(
        || Ok(()),
        |_| panic!("a courier that ended delivers nothing"),
    );
    fixture
        .registry
        .lock()
        .unwrap()
        .recover_conversation_claims(uuid::Uuid::new_v4(), &BTreeMap::new(), &BTreeSet::new())
        .unwrap();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
}

#[test]
fn a_restarted_courier_replays_failed_releases_and_preserves_settled_mail() {
    let mut fixture = Delivering::new(&[
        "Confirmed",
        "PreDispatch",
        "DispatchedLocal",
        "Read",
        "Legacy",
    ]);
    let hand_over = |messages: &[Message]| {
        fixture
            .courier
            .hand_over(
                messages,
                messages[0].id,
                fixture.session,
                &fixture.actor.handle,
                chat::runtime::CourierEntry::Prompt,
                Waits::PASS,
                false,
            )
            .unwrap()
            .0
    };
    assert!(matches!(hand_over(&fixture.messages[..1]), HandOver::Given));
    // A 32-byte PreDispatch claim (crashed before mark_claim_dispatched / prompt)
    // must be replayed on restart.
    let pre_dispatch = fixture
        .registry
        .lock()
        .unwrap()
        .deliver_messages(
            &[fixture.messages[1].id],
            fixture.session,
            super::super::now(),
            fixture.courier.0.claim_epoch,
        )
        .unwrap();
    assert_eq!(pre_dispatch.ids, [fixture.messages[1].id]);
    // A 33-byte DispatchedLocal claim (local actor without surviving Once
    // journal, whose release failed before restart) stays delivered rather
    // than risking a double-send.
    let fault = fixture.block_claim_release(fixture.messages[2].id);
    fixture.actor.set_persons_queue(true);
    assert!(matches!(
        hand_over(&fixture.messages[2..4]),
        HandOver::Waits
    ));
    assert_eq!(fixture.actor.prompt_count(), 1);
    let path = {
        let mut registry = fixture.registry.lock().unwrap();
        let now = super::super::now();
        registry
            .acknowledge_messages(
                Some(Lineage(fixture.session)),
                Some(fixture.session),
                &Receipt {
                    ids: vec![fixture.messages[3].id],
                },
                now,
            )
            .unwrap();
        assert!(
            registry
                .deliver_message(fixture.messages[4].id, fixture.session, now)
                .unwrap()
        );
        registry.path().to_owned()
    };
    fault
        .execute(
            "UPDATE messages SET delivery_claim = randomblob(16) WHERE id = ?1",
            [fixture.messages[4].id.to_string()],
        )
        .unwrap();
    fault
        .execute_batch("DROP TRIGGER fail_claim_release")
        .unwrap();
    drop(fault);

    fixture.actor.settle();
    fixture.actor.set_persons_queue(false);
    let reopened = crate::host::model::Registry::at(&path).unwrap();
    fixture.registry = Arc::new(Mutex::new(reopened));
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
        state
            .services
            .set_mailbox_seal(Some(fixture.courier.0.seal.clone()));
        state
            .services
            .set_delivered_frames(fixture.courier.0.frames.clone());
    }
    let restarted = Courier::start(&fixture.host).unwrap();
    restarted.wait_for_scan(0);
    assert_eq!(
        fixture.actor.prompt_texts(),
        [
            FramedPrompt::batch(&fixture.messages[..1], 0).text,
            FramedPrompt::batch(&fixture.messages[1..2], 0).text,
        ]
    );
    assert_eq!(
        fixture.states(),
        [
            (State::Delivered, Some(fixture.session)),
            (State::Delivered, Some(fixture.session)),
            (State::Delivered, Some(fixture.session)),
            (State::Read, Some(fixture.session)),
            (State::Delivered, Some(fixture.session)),
        ]
    );
    fixture.actor.close();
}

#[test]
fn recover_claims_settles_taken_messages_via_retained_helper_without_replaying() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let host = crate::host::service::test_host();
    let session = TerminalId::new();
    let source = chat::Session {
        id: session,
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(directory.path().into()).unwrap(),
            session_id: None,
            draft_model: None,
        },
    };
    let (mut handle, helper) =
        chat::runtime::Handle::fixture_scripted(&source, Err("fixture has no account".into()));
    handle.fixture_opens_frames();
    {
        let mut state = host.lock().unwrap();
        let exec_instance = handle.actor_identity().unwrap().instance;
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            exec_instance,
            &source,
            BTreeMap::from([(1, true)]),
            BTreeMap::new(),
        );
        state.chats.insert(
            session,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    }

    let created = super::super::now() - 1_000;
    let make = |body: &str, offset: u64| Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            session: None,
            title: None,
            device: None,
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: created + offset,
    };
    let taken = make("Already taken", 0);
    let untaken = make("Killed before begin_recorded", 1);
    let in_flight = make("Still deciding in helper", 2);
    let claim_now = super::super::now();
    let old_epoch = uuid::Uuid::new_v4();
    {
        let mut store = crate::host::model::Registry::at(&path).unwrap();
        for entry in [&taken, &untaken, &in_flight] {
            store.post_message(entry).unwrap();
        }
        // Not recorded in `delivered_frames`, so `untaken` is proved unsent
        // while `taken` was already taken by the helper.
        let claimed = store
            .deliver_messages(&[taken.id, untaken.id], session, claim_now, old_epoch)
            .unwrap();
        assert_eq!(claimed.ids, [taken.id, untaken.id]);
    }

    // Reopen the store to verify recovery uses persisted seal and frames.
    let reopened = crate::host::model::Registry::at(&path).unwrap();
    let seal = Arc::new(Seal::new(reopened.mailbox_key().unwrap()));
    let frames = Arc::new(reopened.open_delivered_frames().unwrap());
    let registry = Arc::new(Mutex::new(reopened));
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        seal,
        frames: Some(frames),
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));

    // Prohibit resetting taken or in-flight messages back to pending even
    // transiently.
    let guard_db = rusqlite::Connection::open(&path).unwrap();
    guard_db
        .execute_batch(&format!(
            "CREATE TRIGGER forbid_settled_pending BEFORE UPDATE OF state ON messages
             WHEN OLD.id IN ('{}', '{}') AND NEW.state = 'pending'
             BEGIN SELECT RAISE(ABORT, 'settled message must not reset to pending'); END;",
            taken.id, in_flight.id,
        ))
        .unwrap();

    let pending = helper.hold_next_json("taken");
    std::thread::scope(|scope| {
        let recovered = scope.spawn(|| courier.recover_claims(&host));
        pending
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("claim recovery must ask the live retained helper")
            .send(serde_json::json!([name(&taken.id)]))
            .unwrap();
        assert_eq!(recovered.join().unwrap(), None);
    });

    assert_eq!(helper.script.lock().unwrap().calls_of("taken"), 1);
    assert_eq!(helper.script.lock().unwrap().calls_of("input"), 0);
    let stored_claim = |id: MessageId| {
        guard_db
            .query_row(
                "SELECT delivery_claim FROM messages WHERE id = ?1",
                [id.to_string()],
                |row| row.get::<_, Option<Vec<u8>>>(0),
            )
            .unwrap()
    };
    {
        let store = registry.lock().unwrap();
        let kept = store.message(taken.id).unwrap().unwrap();
        assert_eq!(kept.state, State::Delivered);
        assert_eq!(kept.to.session, Some(session));
        assert_eq!(stored_claim(taken.id), None);

        let returned = store.message(untaken.id).unwrap().unwrap();
        assert_eq!(returned.state, State::Pending);
        assert_eq!(returned.to.session, None);
        assert_eq!(stored_claim(untaken.id), None);
    }

    // An admitted prompt still being decided in the helper (`named.taken ==
    // false`) is omitted by `already_taken`, yet its frame is already in
    // `delivered_frames`. Recovery must keep it delivered rather than reset
    // it to pending where inbox, hook, or another session could duplicate it.
    registry
        .lock()
        .unwrap()
        .deliver_messages(&[in_flight.id], session, claim_now + 1, old_epoch)
        .unwrap();
    let evidence =
        FramedPrompt::batch([&in_flight], claim_now + 1).evidence(&courier.0.seal, session);
    let frames = courier.0.frames.as_ref().unwrap();
    assert!(frames.record(session, &evidence).unwrap());
    let pending = helper.hold_next_json("taken");
    std::thread::scope(|scope| {
        let recovered = scope.spawn(|| courier.recover_claims(&host));
        pending
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("claim recovery must ask the live retained helper")
            .send(serde_json::json!([]))
            .unwrap();
        assert_eq!(recovered.join().unwrap(), None);
    });
    assert_eq!(helper.script.lock().unwrap().calls_of("taken"), 2);
    assert_eq!(helper.script.lock().unwrap().calls_of("input"), 0);
    let kept = registry
        .lock()
        .unwrap()
        .message(in_flight.id)
        .unwrap()
        .unwrap();
    assert_eq!(kept.state, State::Delivered);
    assert_eq!(kept.to.session, Some(session));
    assert_eq!(stored_claim(in_flight.id), None);
}

#[test]
fn recover_claims_retries_transient_taken_error_and_falls_back_when_helper_is_lost() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let host = crate::host::service::test_host();
    let session = TerminalId::new();
    let source = chat::Session {
        id: session,
        proof: Some(host.lock().unwrap().proof().clone()),
        terminal: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(directory.path().into()).unwrap(),
            session_id: None,
            draft_model: None,
        },
    };
    let (mut handle, helper) =
        chat::runtime::Handle::fixture_scripted(&source, Err("fixture has no account".into()));
    handle.fixture_opens_frames();
    {
        let mut state = host.lock().unwrap();
        let exec_instance = handle.actor_identity().unwrap().instance;
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            exec_instance,
            &source,
            BTreeMap::from([(1, true)]),
            BTreeMap::new(),
        );
        state.chats.insert(
            session,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    }

    let created = super::super::now() - 1_000;
    let make = |body: &str, offset: u64| Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(session)),
            session: None,
            title: None,
            device: None,
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: created + offset,
    };
    let unsent = make("Unsent before transient RPC error", 0);
    let lost_unsent = make("Unsent before helper died", 1);
    let lost_recorded = make("Recorded before helper died", 2);
    let claim_now = super::super::now();
    let old_epoch = uuid::Uuid::new_v4();

    let mut store = crate::host::model::Registry::at(&path).unwrap();
    for entry in [&unsent, &lost_unsent, &lost_recorded] {
        store.post_message(entry).unwrap();
    }
    store
        .deliver_messages(&[unsent.id], session, claim_now, old_epoch)
        .unwrap();
    let seal = Arc::new(Seal::new(store.mailbox_key().unwrap()));
    let frames = Arc::new(store.open_delivered_frames().unwrap());
    let registry = Arc::new(Mutex::new(store));
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        seal: seal.clone(),
        frames: Some(frames.clone()),
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));
    let db = rusqlite::Connection::open(&path).unwrap();
    let stored_claim = |id: MessageId| {
        db.query_row(
            "SELECT delivery_claim FROM messages WHERE id = ?1",
            [id.to_string()],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        )
        .unwrap()
    };

    // Transient RPC failure on a live capable helper keeps the claim intact
    // and schedules a retry instead of dropping unsent mail.
    assert!(courier.recover_claims(&host).is_some());
    assert_eq!(helper.script.lock().unwrap().calls_of("taken"), 1);
    let unsent_stored = registry
        .lock()
        .unwrap()
        .message(unsent.id)
        .unwrap()
        .unwrap();
    assert_eq!(unsent_stored.state, State::Delivered);
    assert!(stored_claim(unsent.id).is_some());

    // Once the helper answers `taken`, the unrecorded claim returns to pending.
    let pending = helper.hold_next_json("taken");
    std::thread::scope(|scope| {
        let recovered = scope.spawn(|| courier.recover_claims(&host));
        pending
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("retry must ask the live retained helper again")
            .send(serde_json::json!([]))
            .unwrap();
        assert_eq!(recovered.join().unwrap(), None);
    });
    assert_eq!(helper.script.lock().unwrap().calls_of("taken"), 2);
    let returned = registry
        .lock()
        .unwrap()
        .message(unsent.id)
        .unwrap()
        .unwrap();
    assert_eq!(returned.state, State::Pending);
    assert_eq!(returned.to.session, None);
    assert_eq!(stored_claim(unsent.id), None);

    // Once the helper is lost, recovery skips `taken` and resolves directly
    // from `delivered_frames`.
    {
        let mut store = registry.lock().unwrap();
        store
            .deliver_messages(&[lost_unsent.id], session, claim_now + 1, old_epoch)
            .unwrap();
        store
            .deliver_messages(&[lost_recorded.id], session, claim_now + 2, old_epoch)
            .unwrap();
    }
    let evidence = FramedPrompt::batch([&lost_recorded], claim_now + 2).evidence(&seal, session);
    assert!(frames.record(session, &evidence).unwrap());
    let lost = host.chat_presentation().handle(session).unwrap();
    lost.fixture_lose_helper();

    assert_eq!(courier.recover_claims(&host), None);
    assert_eq!(helper.script.lock().unwrap().calls_of("taken"), 2);
    {
        let store = registry.lock().unwrap();
        let pending_msg = store.message(lost_unsent.id).unwrap().unwrap();
        assert_eq!(pending_msg.state, State::Pending);
        assert_eq!(pending_msg.to.session, None);
        assert_eq!(stored_claim(lost_unsent.id), None);

        let delivered_msg = store.message(lost_recorded.id).unwrap().unwrap();
        assert_eq!(delivered_msg.state, State::Delivered);
        assert_eq!(delivered_msg.to.session, Some(session));
        assert_eq!(stored_claim(lost_recorded.id), None);
    }
}

#[test]
fn recover_claims_replays_claim_killed_before_recording_delivered_frames() {
    let mut fixture = Delivering::new(&["Killed before begin_recorded"]);
    let path = {
        let mut store = fixture.registry.lock().unwrap();
        let claim_now = super::super::now();
        let old_epoch = uuid::Uuid::new_v4();
        let claim = store
            .deliver_messages(
                &[fixture.messages[0].id],
                fixture.session,
                claim_now,
                old_epoch,
            )
            .unwrap();
        assert_eq!(claim.ids, [fixture.messages[0].id]);
        store.path().to_owned()
    };
    // No `delivered_frames` record was written (killed before `begin_recorded`).
    // Reopen with persisted seal and frame store.
    let reopened = crate::host::model::Registry::at(&path).unwrap();
    let seal = Arc::new(Seal::new(reopened.mailbox_key().unwrap()));
    let frames = Arc::new(reopened.open_delivered_frames().unwrap());
    fixture.registry = Arc::new(Mutex::new(reopened));
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
        state.services.set_mailbox_seal(Some(seal));
        state.services.set_delivered_frames(Some(frames));
    }

    let restarted = Courier::start(&fixture.host).unwrap();
    restarted.wait_for_scan(0);
    assert_eq!(
        fixture.actor.prompt_texts(),
        [FramedPrompt::batch(&fixture.messages, 0).text]
    );
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    let db = rusqlite::Connection::open(&path).unwrap();
    let claim: Option<Vec<u8>> = db
        .query_row(
            "SELECT delivery_claim FROM messages WHERE id = ?1",
            [fixture.messages[0].id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claim, None);
    drop(restarted);
    fixture.actor.close();
}

#[test]
fn recover_claims_keeps_claim_recorded_in_delivered_frames_without_replaying() {
    for reopen_under_new_session in [false, true] {
        let mut fixture = Delivering::new(&["First sent", "Second sent"]);
        let original_session = fixture.session;
        let ids = [fixture.messages[0].id, fixture.messages[1].id];
        let claim_now = super::super::now();
        let old_epoch = uuid::Uuid::new_v4();
        let path = {
            let mut store = fixture.registry.lock().unwrap();
            let seal = Seal::new(store.mailbox_key().unwrap());
            let frames = store.open_delivered_frames().unwrap();
            let claim = store
                .deliver_messages(&ids, original_session, claim_now, old_epoch)
                .unwrap();
            assert_eq!(claim.ids, ids);
            let evidence =
                FramedPrompt::batch(&fixture.messages, claim_now).evidence(&seal, original_session);
            assert!(frames.record(original_session, &evidence).unwrap());
            store.path().to_owned()
        };

        // Reopen with persisted seal and frame store (simulating crash after
        // `begin_recorded` and before `settle_conversation_claim`).
        let mut reopened = crate::host::model::Registry::at(&path).unwrap();
        let seal = Arc::new(Seal::new(reopened.mailbox_key().unwrap()));
        let frames = Arc::new(reopened.open_delivered_frames().unwrap());
        let active_session = if reopen_under_new_session {
            let successor = TerminalId::new();
            drop(
                reopened
                    .succeed(successor, original_session, None, |_| false)
                    .unwrap(),
            );
            let mut state = fixture.host.lock().unwrap();
            let mut record = state.chats.remove(&original_session).unwrap();
            record.with_session_mut(|session| session.id = successor);
            state.chats.insert(successor, record);
            successor
        } else {
            original_session
        };
        let fresh = Message {
            id: MessageId::new(),
            from: Party::user(),
            to: Party {
                lineage: Some(Lineage(original_session)),
                session: None,
                title: None,
                device: None,
            },
            reply_to: None,
            body: "Fresh after restart".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: claim_now + 1,
        };
        reopened.post_message(&fresh).unwrap();
        fixture.registry = Arc::new(Mutex::new(reopened));
        {
            let state = fixture.host.lock().unwrap();
            state
                .services
                .set_execution_registry(Some(fixture.registry.clone()));
            state.services.set_mailbox_seal(Some(seal));
            state.services.set_delivered_frames(Some(frames));
        }

        let restarted = Courier::start(&fixture.host).unwrap();
        restarted.wait_for_scan(0);
        // Only the fresh message is delivered; the recorded orphaned batch is
        // settled as delivered without replaying twice.
        assert_eq!(
            fixture.actor.prompt_texts(),
            [FramedPrompt::batch([&fresh], 0).text],
            "reopen_under_new_session={reopen_under_new_session}"
        );
        assert_eq!(
            fixture.states(),
            [
                (State::Delivered, Some(original_session)),
                (State::Delivered, Some(original_session)),
            ],
            "reopen_under_new_session={reopen_under_new_session}"
        );
        let fresh_stored = fixture
            .registry
            .lock()
            .unwrap()
            .message(fresh.id)
            .unwrap()
            .unwrap();
        assert_eq!(fresh_stored.state, State::Delivered);
        assert_eq!(fresh_stored.to.session, Some(active_session));
        let db = rusqlite::Connection::open(&path).unwrap();
        for id in ids {
            let claim: Option<Vec<u8>> = db
                .query_row(
                    "SELECT delivery_claim FROM messages WHERE id = ?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(claim, None);
        }
        drop(restarted);
        fixture.actor.close();
    }
}

#[test]
fn recover_claims_keeps_recorded_batch_when_a_sibling_was_already_read() {
    let mut fixture = Delivering::new(&["Still claimed", "Read before crash"]);
    let ids = [fixture.messages[0].id, fixture.messages[1].id];
    let claim_now = super::super::now();
    let old_epoch = uuid::Uuid::new_v4();
    let path = {
        let mut store = fixture.registry.lock().unwrap();
        let seal = Seal::new(store.mailbox_key().unwrap());
        let frames = store.open_delivered_frames().unwrap();
        let claim = store
            .deliver_messages(&ids, fixture.session, claim_now, old_epoch)
            .unwrap();
        assert_eq!(claim.ids, ids);
        let evidence =
            FramedPrompt::batch(&fixture.messages, claim_now).evidence(&seal, fixture.session);
        assert!(frames.record(fixture.session, &evidence).unwrap());
        store
            .acknowledge_messages(
                Some(Lineage(fixture.session)),
                Some(fixture.session),
                &Receipt { ids: vec![ids[1]] },
                claim_now + 5,
            )
            .unwrap();
        store.path().to_owned()
    };

    let reopened = crate::host::model::Registry::at(&path).unwrap();
    let seal = Arc::new(Seal::new(reopened.mailbox_key().unwrap()));
    let frames = Arc::new(reopened.open_delivered_frames().unwrap());
    fixture.registry = Arc::new(Mutex::new(reopened));
    {
        let state = fixture.host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(fixture.registry.clone()));
        state.services.set_mailbox_seal(Some(seal));
        state.services.set_delivered_frames(Some(frames));
    }

    let restarted = Courier::start(&fixture.host).unwrap();
    restarted.wait_for_scan(0);
    assert_eq!(fixture.actor.prompt_count(), 0);
    assert_eq!(
        fixture.states(),
        [
            (State::Delivered, Some(fixture.session)),
            (State::Read, Some(fixture.session)),
        ]
    );
    let db = rusqlite::Connection::open(&path).unwrap();
    let claim: Option<Vec<u8>> = db
        .query_row(
            "SELECT delivery_claim FROM messages WHERE id = ?1",
            [ids[0].to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claim, None);
    drop(restarted);
    fixture.actor.close();
}

#[test]
fn the_courier_wakes_at_a_claim_retry_deadline_without_an_edge() {
    let fixture = Delivering::new(&["Refused"]);
    fixture
        .host
        .services()
        .set_execution_registry(Some(fixture.registry.clone()));
    fixture.actor.set_persons_queue(true);
    let claim = fixture
        .registry
        .lock()
        .unwrap()
        .deliver_messages(
            &[fixture.messages[0].id],
            fixture.session,
            super::super::now(),
            fixture.courier.0.claim_epoch,
        )
        .unwrap();
    let (report, observed) = std::sync::mpsc::channel();
    let owner = fixture.courier.clone();
    let thread = std::thread::spawn(move || {
        let mut settlement = Some(ClaimSettlement {
            claim,
            outcome: ClaimOutcome::ReturnPending,
        });
        owner.run_with(
            || Ok(()),
            |host| {
                let now = super::super::now();
                if let Some(settlement) = settlement.take() {
                    owner.queue_claim_retries([settlement], false, now + 500);
                }
                let due = owner.deliver(host, true)?;
                report.send((now, due)).unwrap();
                Ok(due)
            },
        );
    });
    let _courier = Courier {
        handle: fixture.courier.clone(),
        thread: Some(thread),
    };
    let (_, retry_at) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let (retried_at, next) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(retried_at >= retry_at.unwrap());
    assert_eq!(next, None);
    assert_eq!(fixture.states(), [(State::Pending, None)]);
    assert_eq!(fixture.courier.0.state.lock().unwrap().generation, 0);
}

#[test]
fn fallback_answers_are_collected_while_another_recipient_holds_a_prompt() {
    let fixture = Delivering::new(&["Late steer"]);
    fixture.hold_fallback_steer();
    let mut other = Delivering::new(&["Unrelated prompt"]);
    let record = other
        .host
        .lock()
        .unwrap()
        .chats
        .remove(&other.session)
        .unwrap();
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .insert(other.session, record);
    fixture
        .registry
        .lock()
        .unwrap()
        .post_message(&other.messages[0])
        .unwrap();
    other.actor.begin_request();

    let (completed_while_held, steer_state) = std::thread::scope(|scope| {
        let (finished, result) = std::sync::mpsc::channel();
        let courier = &fixture.courier;
        let host = &fixture.host;
        scope.spawn(move || {
            let _ = finished.send(courier.deliver(host, true));
        });
        other.actor.wait_for_queued_prompt();
        fixture.actor.set_state("refuse-steer");
        fixture.actor.handle.check_update_readiness().unwrap();
        let completed_while_held = result.recv_timeout(ANSWER_RECHECK * 3);
        let steer_state = fixture.states();
        other.actor.release_request();
        (completed_while_held, steer_state)
    });

    completed_while_held
        .expect("the unrelated prompt held up the fallback refusal")
        .unwrap();
    assert_eq!(steer_state, fixture.all(State::Pending));
}

#[test]
fn fallback_answers_wake_a_quiescent_courier_at_the_retry_deadline() {
    let fixture = Delivering::new(&["Late steer"]);
    fixture.hold_fallback_steer();
    let (report, observed) = std::sync::mpsc::channel();
    let owner = fixture.courier.clone();
    let mut actor = Some(fixture.actor.handle.clone());
    let thread = std::thread::spawn(move || {
        owner.run_with(
            || Ok(()),
            |host| {
                let began = super::super::now();
                let generation = owner.0.state.lock().unwrap().generation;
                let due = owner.deliver(host, true)?;
                if let Some(actor) = actor.take() {
                    // The reply arrives after the first scan, without a wake edge.
                    actor.command(chat::Command::SetModel {
                        model: "answer-steer".into(),
                        reasoning: None,
                    })?;
                    actor.check_update_readiness()?;
                }
                report.send((began, generation, due)).unwrap();
                Ok(due)
            },
        );
    });
    let _courier = Courier {
        handle: fixture.courier.clone(),
        thread: Some(thread),
    };
    let (began, generation, due) = observed.recv_timeout(Duration::from_secs(5)).unwrap();
    let due = due.expect("the outstanding answer needs a timer");
    assert!(due >= began + ANSWER_RECHECK.as_millis() as u64);
    let (retried_at, retry_generation, next) =
        observed.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(retried_at >= due);
    assert_eq!(retry_generation, generation, "no edge woke the courier");
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    assert_eq!(next, None, "no fallback timer remains after settlement");
}

#[test]
fn the_courier_collects_a_late_refusal_when_the_answer_thread_cannot_start() {
    let mut fixture = Delivering::new(&["Late"]);
    fixture.hold_fallback_steer();
    fixture.actor.set_state("refuse-steer");
    fixture.actor.handle.check_update_readiness().unwrap();
    fixture.courier.deliver(&fixture.host, true).unwrap();
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    fixture.actor.settle();
    fixture.pass();
    fixture.assert_batch();
    fixture.actor.close();
}

#[test]
fn a_steer_refused_after_its_recipient_read_it_is_not_given_again() {
    // Read in one call, or as `cagents inbox` reads: a peek, then a
    // receipt for what it has yet to read.
    for receipted in [false, true] {
        let mut fixture = Delivering::new(&["First", "Second"]);
        fixture.actor.set_state("busy");
        fixture.actor.set_state("steer-late");
        fixture.pass();
        assert_eq!(fixture.states(), fixture.all(State::Delivered));
        // While the provider holds its answer, the recipient reads them
        // in its inbox's history.
        let lineage = fixture.messages[0].to.lineage;
        let query = Inbox {
            all: true,
            replies_to: None,
        };
        let mut registry = fixture.registry.lock().unwrap();
        if receipted {
            let peeked = registry.peek_messages(lineage, &query).unwrap();
            assert!(
                peeked
                    .iter()
                    .all(|message| message.state == State::Delivered)
            );
            let ids = peeked.iter().map(|message| message.id).collect();
            registry
                .acknowledge_messages(
                    lineage,
                    Some(fixture.session),
                    &Receipt { ids },
                    super::super::now(),
                )
                .unwrap();
        } else {
            let read = registry
                .read_messages(lineage, Some(fixture.session), &query, super::super::now())
                .unwrap();
            assert_eq!(read.len(), 2);
            assert!(read.iter().all(|message| message.state == State::Read));
        }
        drop(registry);
        // Read where they were given.
        let read_where_given = vec![(State::Read, Some(fixture.session)); 2];
        assert_eq!(fixture.states(), read_where_given, "receipted {receipted}");
        // Refused at last, they are not given again: the recipient has
        // them.
        fixture.actor.set_state("refuse-steer");
        await_answers(&fixture);
        assert_eq!(fixture.states(), read_where_given, "receipted {receipted}");
        fixture.actor.settle();
        fixture.pass();
        assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
        fixture.actor.close();
    }
}

#[test]
fn a_steer_taken_after_the_courier_stopped_waiting_stays_delivered_once() {
    let mut fixture = Delivering::new(&["First"]);
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steer-late");
    fixture.pass();
    fixture.actor.set_state("answer-steer");
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.settle();
    fixture.pass();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
    fixture.actor.close();
}

impl Delivering {
    fn hold_fallback_steer(&self) {
        self.host
            .services()
            .set_execution_registry(Some(self.registry.clone()));
        self.courier.0.state.lock().unwrap().fail_answer_spawn = true;
        self.actor.set_state("busy");
        self.actor.set_state("steer-late");
        self.pass();
        // Claimed before the provider has it: this tells a pass that gave
        // nothing from a provider that never got it.
        assert_eq!(self.states(), self.all(State::Delivered));
        self.actor.wait_for_held_steer();
    }

    /// Restarts the conversation with a fresh provider, idle.
    fn restart(&mut self) {
        self.actor = crate::chat::runtime::courier_tests::RequestRaceFixture::new();
        self.host
            .lock()
            .unwrap()
            .chats
            .get_mut(&self.session)
            .unwrap()
            .set_handle_for_test(self.actor.handle.clone());
    }
}

#[test]
fn a_steer_the_provider_closes_without_starting_reaches_it_once_after_a_restart() {
    // Like Claude Code, the provider holds the steer for its turn's next
    // step and exits before that step comes.
    let mut fixture = Delivering::with(
        &["First", "Second"],
        crate::chat::runtime::courier_tests::RequestRaceFixture::closing_at_steer(false),
    );
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steer-deferred");
    fixture.pass();
    await_answers(&fixture);
    assert!(fixture.actor.steered_texts().is_empty());
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    fixture.restart();
    fixture.pass();
    fixture.assert_batch();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 1, "once");
    fixture.actor.close();
}

#[test]
fn a_steer_the_provider_starts_as_it_closes_is_not_given_again() {
    let mut fixture = Delivering::with(
        &["First"],
        crate::chat::runtime::courier_tests::RequestRaceFixture::closing_at_steer(true),
    );
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steer-deferred");
    fixture.pass();
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.restart();
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
    fixture.actor.close();
}

#[test]
fn a_conversation_closed_before_answering_a_steer_leaves_nothing_waiting() {
    let mut fixture = Delivering::new(&["First"]);
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steer-late");
    fixture.pass();
    // The pass queues the steer without waiting for the actor to take it.
    fixture.actor.wait_for_held_steer();
    assert_eq!(
        fixture
            .courier
            .0
            .answering
            .load(std::sync::atomic::Ordering::Acquire),
        1
    );
    // Its provider goes with the steer unanswered: it may have taken
    // it, so the message stays delivered, and nothing waits on.
    fixture.actor.close();
    await_answers(&fixture);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.restart();
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 0, "never given again");
    fixture.actor.close();
}

#[test]
fn a_receipt_says_a_message_read_while_its_run_went_unconfirmed_arrived() {
    let fixture = Delivering::new(&["First"]);
    let message = fixture.messages[0].clone();
    let mut delivery = Delivery {
        sent: Sent {
            message: message.clone(),
            reach: Reach::Conversation,
        },
        recipient: None,
        taken: None,
    };
    // Given to a run, and unread, the receipt is left as it was.
    let run_session = TerminalId::new();
    assert!(
        fixture
            .registry
            .lock()
            .unwrap()
            .deliver_message(message.id, run_session, super::super::now())
            .unwrap()
    );
    note_read_meanwhile(&mut delivery, &fixture.registry.lock().unwrap());
    assert_eq!(delivery.sent.message, message);
    // Read in the inbox's history meanwhile, it arrived where it was
    // given.
    fixture
        .registry
        .lock()
        .unwrap()
        .read_messages(
            message.to.lineage,
            Some(fixture.session),
            &Inbox {
                all: true,
                replies_to: None,
            },
            super::super::now(),
        )
        .unwrap();
    note_read_meanwhile(&mut delivery, &fixture.registry.lock().unwrap());
    assert_eq!(delivery.sent.message.state, State::Read);
    assert_eq!(delivery.sent.message.to.session, Some(run_session));
    let mut fixture = fixture;
    fixture.actor.close();
}

/// A run of a message can wait for hours behind the agent's turn, which may
/// read the message in its inbox meanwhile.
#[test]
fn a_run_given_late_says_when_its_message_was_sent_and_that_it_was_read() {
    let mut fixture = Delivering::new(&["First"]);
    let message = fixture.messages[0].clone();
    let agent = crate::model::AgentId::new();
    let request = message_run(agent, &message, &Seal::new([7; 32]));
    let soon = message.created_ms + 1_000;
    let later = message.created_ms + 2 * 60 * 60 * 1000;
    assert_eq!(given_late(&fixture.registry, &request, soon), "");
    assert_eq!(
        given_late(&fixture.registry, &request, later),
        "; sent 2 hours ago"
    );
    fixture
        .registry
        .lock()
        .unwrap()
        .read_messages(
            message.to.lineage,
            Some(fixture.session),
            &Inbox {
                all: true,
                replies_to: None,
            },
            soon,
        )
        .unwrap();
    assert_eq!(
        given_late(&fixture.registry, &request, later),
        "; sent 2 hours ago; you already read it in your inbox"
    );
    // A run made of no message says nothing.
    let request = crate::agent_execution::Submit {
        idempotency_key: "own".into(),
        ..request
    };
    assert_eq!(given_late(&fixture.registry, &request, later), "");
    fixture.actor.close();
}

#[test]
fn a_running_turn_takes_no_message_ahead_of_what_the_person_wrote() {
    let mut fixture = Delivering::new(&["First"]);
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steerable");
    fixture.actor.set_persons_queue(true);
    fixture.pass();
    fixture.actor.set_persons_queue(false);
    // A window holding follow-ups for the next turn holds a steer back
    // with no deadline: the next turn is the person's to start.
    fixture.hold_followups(true);
    assert_eq!(fixture.pass(), None);
    assert!(fixture.actor.steered_texts().is_empty());
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    fixture.hold_followups(false);
    fixture.pass();
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn a_sender_learns_how_its_message_reached_the_conversation() {
    let mut fixture = Delivering::new(&["Into the turn"]);
    fixture.actor.set_state("busy");
    let message = &fixture.messages[0];
    assert_eq!(
        fixture
            .courier
            .hand_now(&fixture.host, message, None, None)
            .unwrap(),
        None,
        "a turn that cannot be steered keeps it waiting"
    );
    fixture.actor.set_state("steerable");
    assert_eq!(
        fixture
            .courier
            .hand_now(&fixture.host, message, None, None)
            .unwrap(),
        Some((fixture.session, Taken::Steered))
    );
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();

    // The receipt names the session of the lineage that took it, even
    // when the sender was shown another one, and says how it took it.
    use crate::agent_execution::directory::{Entry, Relation, Surface};
    let member = |id: TerminalId, state| Member {
        session: Entry {
            id,
            surface: Surface::Chat,
            provider: Some(crate::agent::Provider::Claude),
            title: None,
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation: Relation::Peer,
            lineage: Lineage(fixture.session),
        },
        exited: false,
        failure: None,
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing: None,
    };
    let listed = member(TerminalId::new(), crate::agent::ActivityState::Idle);
    // Listed as idle, though it was steered: the receipt keeps the
    // listing's state, and says how it was taken apart from it.
    let taker = member(fixture.session, crate::agent::ActivityState::Idle);
    let receipt = |members: &[Member], taken| {
        let mut delivery = Delivery {
            sent: Sent {
                message: message.clone(),
                reach: Reach::Conversation,
            },
            recipient: Some(listed.clone()),
            taken: None,
        };
        handed_now(&mut delivery, members, fixture.session, taken);
        assert_eq!(delivery.sent.message.state, State::Delivered);
        assert_eq!(delivery.sent.message.to.session, Some(fixture.session));
        delivery
    };
    let steered = receipt(&[listed.clone(), taker.clone()], Taken::Steered);
    let recipient = steered.recipient.as_ref().unwrap();
    assert_eq!(recipient.session.id, fixture.session);
    assert_eq!(recipient.session.state, crate::agent::ActivityState::Idle);
    assert_eq!(said(&steered), Arrival::Steered);
    // No listed session stands in for one the listing does not show: the
    // message names it.
    let unlisted = receipt(std::slice::from_ref(&listed), Taken::NextStep);
    assert!(unlisted.recipient.is_none());
    assert_eq!(said(&unlisted), Arrival::NextStep);
    assert_eq!(
        crate::control::transcript_output::receipt_recipient_label(&unlisted.sent, None),
        unlisted.sent.message.to.label()
    );
    // Asked about again once it was read, or once its conversation closed.
    let mut later = steered;
    later.taken = None;
    later.sent.reach = Reach::Offline;
    assert_eq!(said(&later), Arrival::Prompted);
    later.sent.message.state = State::Read;
    assert_eq!(said(&later), Arrival::Read);
}

/// What `cagents send` tells the sender of `message` when `hand_now`
/// answers `handed`.
fn told(message: &Message, handed: Option<(TerminalId, Taken)>) -> &'static str {
    let mut delivery = Delivery {
        sent: Sent {
            message: message.clone(),
            reach: Reach::Conversation,
        },
        recipient: None,
        taken: None,
    };
    if let Some((session, taken)) = handed {
        handed_now(&mut delivery, &[], session, taken);
    }
    arrival_phrase(said(&delivery))
}

const HANDED: &str = "handed to that conversation, which has yet to confirm it; it is given only once, so there is no need to send it again";

/// What a sent line says of how `delivery` arrived.
fn said(delivery: &Delivery) -> Arrival {
    Arrival::of(
        &delivery.sent,
        None,
        delivery
            .recipient
            .as_ref()
            .map(|member| member.session.state),
        delivery.taken,
    )
}

#[test]
fn a_sender_waits_briefly_for_a_steer_its_provider_takes_at_the_turns_next_step() {
    let mut fixture = Delivering::new(&["At the next step"]);
    fixture.actor.set_state("busy");
    // The provider holds the steer for its turn's next step, as Claude
    // Code does: the sender is told it was handed over, and not held
    // until then.
    fixture.actor.set_state("steer-late");
    let message = fixture.messages[0].clone();
    let started = Instant::now();
    let handed = fixture
        .courier
        .hand_now(&fixture.host, &message, None, None)
        .unwrap();
    assert!(
        started.elapsed() < SENDING_WAIT + Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(handed, Some((fixture.session, Taken::NextStep)));
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    assert_eq!(
        told(&message, handed),
        "handed to that conversation; it arrives at the next step of the turn it is working on"
    );
    // It takes it at last, once.
    fixture.actor.set_state("answer-steer");
    await_answers(&fixture);
    assert_eq!(fixture.actor.steered_texts().len(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn a_sender_whose_message_a_courier_pass_took_first_is_told_it_was_handed_over() {
    let mut fixture = Delivering::new(&["Raced"]);
    let message = fixture.messages[0].clone();
    fixture
        .registry
        .lock()
        .unwrap()
        .deliver_message(message.id, fixture.session, super::super::now())
        .unwrap();
    let handed = fixture
        .courier
        .hand_now(&fixture.host, &message, None, None)
        .unwrap();
    assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
    assert_eq!(told(&message, handed), HANDED);
    assert_eq!(fixture.actor.prompt_count(), 0);
    fixture.actor.close();

    // Nor is it told the conversation took it when its own hand-over
    // gave only another message waiting with it, which the pass left.
    let mut fixture = Delivering::new(&["Raced", "Left"]);
    let message = fixture.messages[0].clone();
    fixture
        .registry
        .lock()
        .unwrap()
        .deliver_message(message.id, fixture.session, super::super::now())
        .unwrap();
    let handed = fixture
        .courier
        .hand_now(&fixture.host, &message, None, None)
        .unwrap();
    assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
    assert_eq!(told(&message, handed), HANDED);
    assert_eq!(fixture.actor.prompt_count(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn a_sender_is_told_of_no_arrival_the_courier_would_not_give() {
    let mut fixture = Delivering::new(&["Not now"]);
    let message = fixture.messages[0].clone();
    // A conversation at its usage limit is not handed it.
    fixture.courier.0.limits.lock().unwrap().insert(
        fixture.session,
        Told {
            limit: Some(UsageLimit {
                summary: "Claude weekly limit reached".into(),
                reset: None,
                resets_at: None,
            }),
            clients: BTreeSet::new(),
        },
    );
    let handed = fixture
        .courier
        .hand_now(&fixture.host, &message, None, None)
        .unwrap();
    assert_eq!(handed, None);
    assert_eq!(
        told(&message, handed),
        "it arrives as soon as that conversation is idle"
    );
    assert_eq!(fixture.actor.prompt_count(), 0);
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    fixture.courier.0.limits.lock().unwrap().clear();
    // Nor is a turn steered while a window holds the person's follow-ups.
    fixture.actor.set_state("busy");
    fixture.actor.set_state("steerable");
    fixture.hold_followups(true);
    assert_eq!(
        fixture
            .courier
            .hand_now(&fixture.host, &message, None, None)
            .unwrap(),
        None
    );
    assert!(fixture.actor.steered_texts().is_empty());
    assert_eq!(fixture.states(), fixture.all(State::Pending));
    fixture.actor.close();

    // A provider that may have queued it without acknowledging it keeps
    // it delivered, never to be given twice, and the sender is told it
    // was handed over, not that it arrived.
    let mut fixture = Delivering::with(
        &["Maybe"],
        crate::chat::runtime::courier_tests::RequestRaceFixture::with_input_failure(true),
    );
    let message = fixture.messages[0].clone();
    let handed = fixture
        .courier
        .hand_now(&fixture.host, &message, None, None)
        .unwrap();
    assert_eq!(handed, Some((fixture.session, Taken::Unconfirmed)));
    assert_eq!(told(&message, handed), HANDED);
    assert_eq!(fixture.actor.prompt_count(), 1);
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn the_persons_queued_message_goes_before_waiting_messages() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture.actor.set_persons_queue(true);
    fixture.pass();
    assert_eq!(
        fixture.actor.prompt_count(),
        0,
        "no courier turn ahead of the person"
    );
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    // Seen without it, then refused by the actor once it is queued: the
    // claim is released, and the messages wait for the next turn's end.
    fixture.actor.set_persons_queue(false);
    assert!(fixture.actor.handle.takes_courier());
    fixture.actor.set_persons_queue(true);
    assert!(
        matches!(
            fixture
                .courier
                .hand_over(
                    &fixture.messages,
                    fixture.messages[0].id,
                    fixture.session,
                    &fixture.actor.handle,
                    chat::runtime::CourierEntry::Prompt,
                    Waits::PASS,
                    false,
                )
                .unwrap()
                .0,
            HandOver::Waits
        ),
        "the turn for the person's queue ends in a wake; no retry is needed"
    );
    assert_eq!(fixture.actor.prompt_count(), 0);
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    fixture.actor.set_persons_queue(false);
    fixture.pass();
    fixture.assert_batch();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn a_window_holding_the_persons_followups_sends_them_first() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture.hold_followups(true);
    let before = super::super::now();
    let until = fixture
        .pass()
        .expect("the courier looks again when it stops waiting");
    let wait = PERSON_FIRST.as_millis() as u64;
    assert!((before + wait..=super::super::now() + wait).contains(&until));
    assert_eq!(fixture.actor.prompt_count(), 0);
    assert_eq!(fixture.states(), fixture.all(State::Pending));

    // The window sends them: the provider is at work on them, and the
    // messages wait for its turn to end.
    fixture.hold_followups(false);
    fixture.actor.set_persons_queue(true);
    fixture.pass();
    assert_eq!(fixture.actor.prompt_count(), 0);
    assert!(
        fixture.courier.0.yielding.lock().unwrap().is_empty(),
        "the next turn waits for its own follow-ups as long again"
    );
    fixture.actor.set_persons_queue(false);
    fixture.pass();
    fixture.assert_batch();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn a_window_that_never_sends_its_followups_holds_messages_back_only_so_long() {
    let mut fixture = Delivering::new(&["First", "Second"]);
    fixture.hold_followups(true);
    let until = fixture.pass().expect("the courier looks again");
    assert_eq!(fixture.actor.prompt_count(), 0);
    // Passes while it waits, with or without messages to deliver, keep
    // when the wait began.
    fixture.courier.forget_yields(&fixture.host);
    assert_eq!(fixture.pass(), Some(until));
    // As if the window had held them, unsent, for the whole wait.
    *fixture
        .courier
        .0
        .yielding
        .lock()
        .unwrap()
        .get_mut(&fixture.session)
        .unwrap() -= PERSON_FIRST.as_millis() as u64;
    fixture.pass();
    fixture.assert_batch();
    assert_eq!(fixture.states(), fixture.all(State::Delivered));
    fixture.actor.close();
}

#[test]
fn yielding_to_the_persons_followups_is_bounded_from_when_it_began() {
    let fixture = Delivering::new(&[]);
    let wait = PERSON_FIRST.as_millis() as u64;
    let start = 1_000_000;
    let yields = |session, now| fixture.courier.yields(session, now);
    assert_eq!(yields(fixture.session, start), Some(start + wait));
    assert_eq!(
        yields(fixture.session, start + wait - 1),
        Some(start + wait)
    );
    assert_eq!(yields(fixture.session, start + wait), None);
    let other = TerminalId::new();
    assert_eq!(yields(other, start + wait), Some(start + 2 * wait));
}

/// A session here that answers a linked computer's session reaches it
/// as soon as that computer takes its mail, so it may wait for an
/// answer; while it does not, it reaches no one.
#[test]
fn mail_for_a_linked_computers_session_reaches_it_while_that_computer_relays() {
    use crate::{
        device_trust::{LinkKey, Relay, Request, peer_lineage, relay_proof},
        host::device_trust,
    };

    let name = "host::agent_execution::mailbox::tests::mail_for_a_linked_computers_session_reaches_it_while_that_computer_relays";
    if super::super::tests::isolated(name).is_some() {
        return;
    }
    let (host, _, path) = super::super::tests::fixture();
    let trust = path.with_file_name("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    device_trust::process_at(
        &trust,
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        },
    )
    .unwrap();
    let (laptop, here) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
    let linked = peer_lineage(peer, laptop);
    let store = registry(&host).unwrap();
    store
        .lock()
        .unwrap()
        .note_peer_lineage(peer, laptop, linked, 1)
        .unwrap();
    let party = |lineage| Party {
        lineage: Some(lineage),
        session: None,
        title: None,
        device: None,
    };
    let answer = |body: &str| {
        let asked = Message {
            id: MessageId::new(),
            from: party(linked),
            to: party(here),
            reply_to: None,
            body: "Which test fails?".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        };
        store.lock().unwrap().post_message(&asked).unwrap();
        let sender = Sender {
            origin: Origin::Child { parent: here },
            session: None,
            title: None,
            device: None,
            id: None,
            asks: false,
        };
        let outgoing = Outgoing {
            to: To::Sender(asked.id.to_string()),
            body: body.into(),
            wait_ms: Some(60_000),
        };
        leave_as(&host, &Authority::default(), sender, outgoing)
            .unwrap()
            .0
            .sent
    };

    let unrelayed = answer("parse() fails");
    assert_eq!(unrelayed.reach, Reach::Offline);
    assert_eq!(unrelayed.message.wait_until_ms, None);

    let client = 71;
    let _delivery = host.lock().unwrap().register_client(client);
    let nonce = device_trust::challenge(&host, client).unwrap();
    relay::serve_at(
        &trust,
        &host,
        client,
        Relay::Authenticate {
            peer,
            proof: relay_proof(&key, &nonce, peer),
        },
    )
    .unwrap();
    let relayed = answer("parse() fails on tabs");
    assert_eq!(relayed.reach, Reach::Inbox);
    assert!(relayed.message.wait_until_ms.is_some());
}

/// The message is tried again on every pass, so whoever can do something about
/// it hears it once: a retry says nothing new.
#[test]
fn whoever_can_help_is_told_once_that_a_parked_conversation_stays_shut() {
    use crate::agent_execution::HostedSession;

    let name = "host::agent_execution::mailbox::tests::whoever_can_help_is_told_once_that_a_parked_conversation_stays_shut";
    if super::super::tests::isolated(name).is_some() {
        return;
    }
    let (host, request, path) = super::super::tests::fixture();
    let store = registry(&host).unwrap();
    let (lead, sender) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
    let child = TerminalId::new();
    let agent = {
        let mut store = store.lock().unwrap();
        let origin = Origin::Child { parent: lead };
        let agent = store.submit_agent(&origin, &request, 1).unwrap().agent.id;
        let recipe = crate::model::LaunchRecipe::shell(path.with_file_name("project")).unwrap();
        let session = HostedSession::Chat(chat::Session {
            id: child,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: None,
                draft_model: None,
            },
        });
        store.bind_agent(agent, None, session).unwrap();
        agent
    };
    let party = |lineage| Party {
        lineage,
        ..Party::user()
    };
    let told = |from: Option<Lineage>, recipient: Lineage| {
        let message = Message {
            id: MessageId::new(),
            from: party(from),
            to: party(Some(recipient)),
            reply_to: None,
            body: "Continue".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now(),
        };
        let kept = || {
            let db = rusqlite::Connection::open(&path).unwrap();
            let mut rows = db
                .prepare("SELECT id, recipient_lineage, body FROM messages")
                .unwrap();
            rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<Vec<(String, Option<String>, String)>, _>>()
                .unwrap()
        };
        let before = kept();
        for _ in 0..2 {
            tell_it_stays_shut(&store, &message, recipient).unwrap();
        }
        let mut new = kept();
        new.retain(|row| !before.contains(row));
        assert_eq!(new.len(), 1, "it is said once");
        let (_, recipient, body) = new.remove(0);
        (recipient, body)
    };

    // The agent that started it can close it, whoever sent the message.
    let close = format!("`cagents agent close {agent}`");
    for from in [None, Some(lead), Some(sender)] {
        let (recipient, body) = told(from, Lineage(child));
        assert_eq!(recipient, Some(lead.to_string()));
        assert!(body.contains(&close), "{body}");
    }
    // Nobody started this one, so its sender hears that no answer comes.
    let chat = Lineage(TerminalId::new());
    let (recipient, body) = told(Some(sender), chat);
    assert_eq!(recipient, Some(sender.to_string()));
    assert!(body.contains("Go on without its answer"), "{body}");
    let (recipient, body) = told(None, chat);
    assert_eq!(recipient, None);
    assert!(body.contains("open it again from Resume"), "{body}");
}

/// A linked computer is told of the sessions here over the relay it proved,
/// beside any mail but no more often than the pace, and no more once it is forgotten, even while it waits.
#[test]
fn a_linked_computer_lists_the_sessions_here_until_it_is_forgotten() {
    use crate::{
        device_trust::{LinkKey, Relay, RelayWatch, Request, RowOwner, peer_lineage, relay_proof},
        host::device_trust,
        terminal_ipc::ProtocolErrorCode,
    };

    let mut fixture = Delivering::new(&[]);
    let host = &fixture.host;
    host.services()
        .set_execution_registry(Some(fixture.registry.clone()));
    let trust = fixture._directory.path().join("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    device_trust::process_at(
        &trust,
        Request::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        },
    )
    .unwrap();
    let client = 71;
    let _delivery = host.lock().unwrap().register_client(client);
    let watch = |refused: Vec<Lineage>, seen| {
        relay::serve_watch(host, client, RelayWatch { refused, seen }, true)
    };
    let unproved = watch(Vec::new(), None).unwrap_err();
    assert_eq!(unproved.code, ProtocolErrorCode::PermissionDenied);

    let nonce = device_trust::challenge(host, client).unwrap();
    relay::serve_at(
        &trust,
        host,
        client,
        Relay::Authenticate {
            peer,
            proof: relay_proof(&key, &nonce, peer),
        },
    )
    .unwrap();

    // Mail that keeps coming does not hold back the list.
    let laptop = Lineage(TerminalId::new());
    let linked = peer_lineage(peer, laptop);
    {
        let mut store = fixture.registry.lock().unwrap();
        store.note_peer_lineage(peer, laptop, linked, 1).unwrap();
        let party = |lineage| Party {
            lineage: Some(lineage),
            session: None,
            title: None,
            device: None,
        };
        store
            .post_message(&Message {
                id: MessageId::new(),
                from: party(Lineage(TerminalId::new())),
                to: party(linked),
                reply_to: None,
                body: "Merged".into(),
                wait_until_ms: None,
                state: State::Pending,
                created_ms: super::super::now(),
            })
            .unwrap();
    }
    let started = Instant::now();
    let news = watch(Vec::new(), None).unwrap();
    assert_eq!(news.mail.len(), 1);
    let directory = news.directory.expect("it holds no list yet");
    let [row] = directory.rows.as_slice() else {
        panic!("one session runs here: {directory:?}");
    };
    assert_eq!(row.session, fixture.session);
    assert_eq!(row.owner, RowOwner::Person);
    assert_eq!(directory.left_out, 0);

    // It is not listed again so soon, whatever is asked and over whichever
    // connection, and mail does not wait until it is.
    let another = client + 1;
    let _another = host.lock().unwrap().register_client(another);
    let nonce = device_trust::challenge(host, another).unwrap();
    let proof = relay_proof(&key, &nonce, peer);
    relay::serve_at(&trust, host, another, Relay::Authenticate { peer, proof }).unwrap();
    let again = |refused| {
        let watch = RelayWatch {
            refused,
            seen: None,
        };
        relay::serve_watch(host, another, watch, true).unwrap()
    };
    let news = again(Vec::new());
    assert_eq!(news.mail.len(), 1);
    if started.elapsed() < Duration::from_secs(1) {
        assert_eq!(news.directory, None);
    }
    let news = again(vec![laptop]);
    assert!(news.mail.is_empty());
    assert_eq!(news.directory.as_ref(), Some(&directory));
    assert!(started.elapsed() >= Duration::from_secs(2));

    // The list it holds is current, so this one waits.
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| watch(vec![laptop], Some(directory.digest)));
        device_trust::process_with(host, &trust, Request::ForgetPeer { peer }).unwrap();
        let ended = waiting.join().unwrap().unwrap_err();
        assert_eq!(ended.code, ProtocolErrorCode::PermissionDenied);
    });
    let forgotten = watch(vec![laptop], None).unwrap_err();
    assert_eq!(forgotten.code, ProtocolErrorCode::PermissionDenied);
    fixture.actor.close();
}

/// A linked computer and a device may be of different releases, whichever is
/// the older. Two that know the second revision tell what waking a session
/// costs; with the first, the same sessions list without it.
#[test]
fn a_computer_and_a_device_of_different_releases_still_list_the_sessions() {
    use crate::{
        control::ControlClient,
        device_trust::{LinkKey, Relay, RelayDirectory, RelayWatch, Request, relay_proof},
        host::device_trust,
        terminal_ipc::capabilities::Capability,
    };

    let mut fixture = Delivering::new(&[]);
    let host = &fixture.host;
    host.services()
        .set_execution_registry(Some(fixture.registry.clone()));
    let trust = fixture._directory.path().join("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    let register = Request::RegisterPeer {
        peer,
        label: "laptop".into(),
        key: key.clone(),
    };
    device_trust::process_at(&trust, register).unwrap();
    let listed = |id, older| {
        let (stream, served) = std::os::unix::net::UnixStream::pair().unwrap();
        let serving = host.clone();
        std::thread::spawn(move || {
            crate::host::client::serve_fixture_user(served, id, serving);
        });
        let mut computer = ControlClient::from_stream(stream).unwrap();
        let nonce = device_trust::challenge(host, id).unwrap();
        let proof = relay_proof(&key, &nonce, peer);
        relay::serve_at(&trust, host, id, Relay::Authenticate { peer, proof }).unwrap();
        assert!(computer.supports(Capability::DeviceSessionsV2));
        if older {
            computer.forget_capability(Capability::DeviceSessionsV2);
        }
        let watch = RelayWatch {
            refused: Vec::new(),
            seen: None,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        let news = computer.relay_watch(watch, deadline).unwrap().unwrap();
        news.directory.expect("it holds no list yet")
    };

    let mut both_new = listed(71, false);
    let rest = both_new.rows[0].rest.expect("the chat rests");
    assert_eq!(rest.context().unwrap().tokens, 42_000);
    let one_older = listed(72, true);
    // Its digest leaves that out too, so that a change to it alone sends an
    // older computer nothing.
    both_new.rows[0].rest = None;
    assert_eq!(one_older, RelayDirectory::of(both_new.rows));
    fixture.actor.close();
}

/// A computer waiting only for mail is not woken by the sessions, and one
/// that lists them is by either.
#[test]
fn changes_to_the_sessions_are_counted_apart_from_mail() {
    let posted = crate::host::model::MailPosted::default();
    let before = posted.generations();
    posted.notify_sessions();
    let sessions = posted.generations();
    assert_eq!(sessions.mail, before.mail);
    assert_ne!(sessions.sessions, before.sessions);
    let started = Instant::now();
    posted.wait_past(before.mail, started + Duration::from_millis(20));
    assert!(started.elapsed() >= Duration::from_millis(20));
    // Already past what was seen, so neither waits.
    let far = Instant::now() + Duration::from_secs(60);
    posted.wait_past_either(before, far);
    posted.notify();
    posted.wait_past_either(sessions, far);
    posted.wait_past(before.mail, far);
    assert!(started.elapsed() < Duration::from_secs(30));
}

/// A sender that asked to be told of what waking a chat costs is told before
/// anything of its message is kept. Everyone else's message is left as ever,
/// and so is one already kept under the same ID.
#[test]
fn a_message_that_would_wake_a_cold_chat_asks_its_sender_first() {
    const HOUR: u64 = 3600 * 1000;
    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    assert!(host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap()
    ));
    let store = registry(&host).unwrap();
    let proof = host.lock().unwrap().proof().clone();
    let session = TerminalId::new();
    let source = crate::chat::Session {
        id: session,
        proof: Some(proof),
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell("/fixture".into()).unwrap(),
            session_id: None,
            draft_model: None,
        },
    };
    let (handle, helper) = crate::chat::runtime::Handle::fixture_scripted(
        &source,
        Err("fixture has no account".into()),
    );
    let active = super::super::now() - 14 * HOUR;
    {
        let mut script = helper.script.lock().unwrap();
        script.finished_at = Some(active);
        script.prompt_cache.requested_at = Some(active);
        script.prompt_cache.ttl_ms = Some(HOUR);
        script.context_tokens = Some(160_000);
    }
    handle.refresh_retained_state().unwrap();
    host.lock().unwrap().chats.insert(
        session,
        crate::host::chat::Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: crate::host::chat::presentation::ChatStream::shared(
                handle,
                uuid::Uuid::new_v4(),
                &source,
                Default::default(),
                Default::default(),
            ),
        },
    );

    let leave = |id: MessageId, asks: bool| {
        let sender = Sender {
            origin: Origin::User,
            session: None,
            title: None,
            device: None,
            id: Some(id),
            asks,
        };
        let outgoing = Outgoing {
            to: To::Session(session.to_string()),
            body: "Which branch?".into(),
            wait_ms: None,
        };
        leave_as(&host, &Authority::default(), sender, outgoing)
    };
    let id = MessageId::new();
    let Err(AcceptanceError::WakesCold {
        session: cold,
        cost,
    }) = leave(id, true)
    else {
        panic!("a cold chat is asked about");
    };
    assert_eq!(cold, session);
    assert_eq!(cost.context_tokens, 160_000);
    assert_eq!(cost.inactive_ms / HOUR, 14);
    assert!(store.lock().unwrap().message(id).unwrap().is_none());

    leave(id, false).unwrap();
    assert!(store.lock().unwrap().message(id).unwrap().is_some());
    leave(id, true).unwrap();
}

/// A relayed reply whose peer has no readable label in `device-trust.json`
/// (blank, whitespace-only, or concurrently forgotten) names `"another computer"`,
/// never the peer's internal UUID.
#[test]
fn a_relayed_reply_without_a_peer_label_names_another_computer() {
    use crate::{
        device_trust::{LinkKey, Relay, RelayReply, Request, peer_lineage, relay_proof},
        host::device_trust,
    };

    let directory = tempfile::tempdir().unwrap();
    let host = crate::host::service::test_host();
    assert!(host.lock().unwrap().install_model(
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap()
    ));
    let store = registry(&host).unwrap();
    let trust = directory.path().join("device-trust.json");
    let (peer, key) = (uuid::Uuid::new_v4(), LinkKey::generate().unwrap());
    let (laptop, here) = (Lineage(TerminalId::new()), Lineage(TerminalId::new()));
    let linked = peer_lineage(peer, laptop);
    let party = |lineage| Party {
        lineage: Some(lineage),
        session: None,
        title: None,
        device: None,
    };
    let original = Message {
        id: MessageId::new(),
        from: party(here),
        to: party(linked),
        reply_to: None,
        body: "Found it in parse()".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::super::now(),
    };
    {
        let mut store = store.lock().unwrap();
        store.note_peer_lineage(peer, laptop, linked, 1).unwrap();
        store.post_message(&original).unwrap();
    }

    let peer_uuid = peer.to_string();
    let mut client: crate::host::state::ClientId = 80;
    let mut authenticate_and_reply = |label: &str, forget_after_auth: bool| {
        client += 1;
        let _delivery = host.lock().unwrap().register_client(client);
        device_trust::process_at(
            &trust,
            Request::RegisterPeer {
                peer,
                label: label.into(),
                key: key.clone(),
            },
        )
        .unwrap();
        let nonce = device_trust::challenge(&host, client).unwrap();
        assert_eq!(
            relay::serve_at(
                &trust,
                &host,
                client,
                Relay::Authenticate {
                    peer,
                    proof: relay_proof(&key, &nonce, peer),
                },
            )
            .unwrap(),
            RelayReply::Authenticated
        );
        if forget_after_auth {
            device_trust::process_at(&trust, Request::ForgetPeer { peer }).unwrap();
        }
        let id = MessageId::new();
        let replied = relay::serve_at(
            &trust,
            &host,
            client,
            Relay::Reply {
                id,
                lineage: laptop,
                title: Some("Lead".into()),
                reply_to: original.id,
                body: "Thanks, fixing it".into(),
                wait_ms: None,
            },
        )
        .unwrap();
        assert!(matches!(replied, RelayReply::Replied { .. }), "{replied:?}");
        let reply = store.lock().unwrap().message(id).unwrap().unwrap();
        assert_eq!(
            reply.from.device.as_deref(),
            Some("another computer"),
            "label={label:?}, forget_after_auth={forget_after_auth}"
        );
        let framed = crate::agent_execution::mailbox::frame(&reply, super::super::now());
        assert!(framed.contains("; sent from another computer"), "{framed}");
        assert!(!framed.contains(&peer_uuid), "{framed}");
    };

    authenticate_and_reply("", false);
    authenticate_and_reply("   ", false);
    authenticate_and_reply("; []", false);
    authenticate_and_reply("laptop", true);
}

#[test]
fn surviving_retained_claims_settle_taken_directly_reset_untaken_and_defer_on_query_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("model.sqlite3");
    let registry: SharedRegistry =
        Arc::new(Mutex::new(crate::host::model::Registry::at(&path).unwrap()));
    let old_epoch = uuid::Uuid::new_v4();
    let new_epoch = uuid::Uuid::new_v4();

    let live_session = TerminalId::new();
    let live_instance = uuid::Uuid::new_v4();
    let flaky_session = TerminalId::new();
    let flaky_instance = uuid::Uuid::new_v4();

    let mk = |to: TerminalId, created_ms: u64, body: &str| Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(to)),
            session: None,
            title: None,
            device: None,
        },
        reply_to: None,
        body: body.into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms,
    };
    let taken_msg = mk(live_session, 1, "already executed by helper");
    let in_flight_msg = mk(live_session, 2, "still deciding inside helper");
    let untaken_msg = mk(live_session, 3, "never reached helper");
    let flaky_msg = mk(flaky_session, 4, "helper transiently unreachable");

    {
        let mut reg = registry.lock().unwrap();
        reg.post_message(&taken_msg).unwrap();
        reg.post_message(&in_flight_msg).unwrap();
        reg.post_exact_user_message(&untaken_msg, live_session)
            .unwrap();
        reg.post_message(&flaky_msg).unwrap();
        let mut live_claim = reg
            .deliver_messages(
                &[taken_msg.id, in_flight_msg.id, untaken_msg.id],
                live_session,
                10,
                old_epoch,
            )
            .unwrap();
        reg.mark_claim_dispatched(&mut live_claim, DispatchTarget::Retained(live_instance))
            .unwrap();
        let mut flaky_claim = reg
            .deliver_messages(&[flaky_msg.id], flaky_session, 11, old_epoch)
            .unwrap();
        reg.mark_claim_dispatched(&mut flaky_claim, DispatchTarget::Retained(flaky_instance))
            .unwrap();
    }

    // Guard against double-send: forbid `taken_msg` and `in_flight_msg` from
    // ever transitioning to `pending`.
    let guard_db = rusqlite::Connection::open(&path).unwrap();
    let stored_claim = |id: MessageId| -> Option<Vec<u8>> {
        guard_db
            .query_row(
                "SELECT delivery_claim FROM messages WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let in_flight_claim_bytes = stored_claim(in_flight_msg.id).unwrap();
    assert_eq!(in_flight_claim_bytes.len(), 49);
    let flaky_claim_bytes = stored_claim(flaky_msg.id).unwrap();
    assert_eq!(flaky_claim_bytes.len(), 49);
    guard_db
        .execute_batch(&format!(
            "CREATE TRIGGER forbid_taken_pending BEFORE UPDATE OF state ON messages
             WHEN OLD.id IN ('{}', '{}') AND NEW.state = 'pending'
             BEGIN SELECT RAISE(ABORT, 'taken or in-flight surviving retained message bounced to pending'); END;",
            taken_msg.id, in_flight_msg.id
        ))
        .unwrap();

    let live_actors = BTreeMap::from([
        (live_session, live_instance),
        (flaky_session, flaky_instance),
    ]);
    let first_pass = registry
        .lock()
        .unwrap()
        .recover_conversation_claims(new_epoch, &live_actors, &BTreeSet::new())
        .unwrap();
    assert!(!first_pass.deferred);
    assert_eq!(first_pass.live_retained.len(), 4);

    // Phase 2 runs outside `registry.lock()`: verify lock is free during callback.
    let mut queried = Vec::new();
    let (deferred, returned_pending) = resolve_live_retained_claims(
        &registry,
        first_pass.live_retained,
        |session, inst, names| {
            assert!(
                registry.try_lock().is_ok(),
                "taken_and_pending must be queried outside registry.lock()"
            );
            queried.push((session, inst, names.to_vec()));
            if session == live_session {
                Ok((vec![name(&taken_msg.id)], vec![name(&in_flight_msg.id)]))
            } else {
                Err("transient helper socket timeout".into())
            }
        },
    )
    .unwrap();
    assert!(
        deferred,
        "in-flight names and transient query errors must defer"
    );
    assert!(returned_pending, "untaken row returned to pending");
    assert_eq!(queried.len(), 2, "batched once per (session, instance)");

    {
        let reg = registry.lock().unwrap();
        assert_eq!(
            reg.message(taken_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(stored_claim(taken_msg.id), None);
        assert_eq!(
            reg.message(in_flight_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(stored_claim(in_flight_msg.id), Some(in_flight_claim_bytes));
        assert_eq!(
            reg.message(untaken_msg.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(stored_claim(untaken_msg.id), None);
        assert!(
            reg.exact_feedback_waits(Lineage(live_session), live_session)
                .unwrap()
        );
        assert_eq!(
            reg.message(flaky_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(stored_claim(flaky_msg.id), Some(flaky_claim_bytes));
    }

    // Retry once `in_flight_msg` settles as taken and the flaky helper responds
    // that it did NOT take `flaky_msg`.
    let second_pass = registry
        .lock()
        .unwrap()
        .recover_conversation_claims(new_epoch, &live_actors, &BTreeSet::new())
        .unwrap();
    assert!(!second_pass.deferred);
    assert_eq!(second_pass.live_retained.len(), 2);
    let (deferred, returned_pending) =
        resolve_live_retained_claims(&registry, second_pass.live_retained, |session, _, _| {
            if session == live_session {
                Ok((vec![name(&in_flight_msg.id)], Vec::new()))
            } else {
                Ok((Vec::new(), Vec::new()))
            }
        })
        .unwrap();
    assert!(!deferred);
    assert!(returned_pending);
    {
        let reg = registry.lock().unwrap();
        assert_eq!(
            reg.message(in_flight_msg.id).unwrap().unwrap().state,
            State::Delivered
        );
        assert_eq!(stored_claim(in_flight_msg.id), None);
        assert_eq!(
            reg.message(flaky_msg.id).unwrap().unwrap().state,
            State::Pending
        );
        assert_eq!(stored_claim(flaky_msg.id), None);
    }
}

#[test]
fn recover_claims_settles_deferred_sending_retained_runs() {
    let name = "host::agent_execution::mailbox::tests::recover_claims_settles_deferred_sending_retained_runs";
    if super::super::tests::isolated(name).is_some() {
        return;
    }
    use crate::{
        agent::Provider,
        agent_execution::{
            Destination, HostedSession, Spec, State as RunState, Submit, Surface, Target, Update,
        },
        host::model::RetainedSendAttempt,
        model::{HostIncarnation, HostSessionProof, ProjectKind},
        workspace_model::ModelEdit,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("model.sqlite3");
    let host = crate::host::service::test_host();
    let current_proof = host.proof().clone();
    let prior_proof = HostSessionProof {
        host_incarnation: HostIncarnation::new("prior-incarnation"),
        ..current_proof.clone()
    };

    let session = TerminalId::new();
    let source = chat::Session {
        id: session,
        proof: Some(current_proof.clone()),
        terminal: None,
        native_continuity: chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: Provider::Claude,
            recipe: crate::model::LaunchRecipe::shell(directory.path().into()).unwrap(),
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
    };
    let (handle, helper) =
        chat::runtime::Handle::fixture_scripted(&source, Err("fixture has no account".into()));
    let actor_instance = handle.surviving_once_actor().unwrap();
    {
        let mut state = host.lock().unwrap();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            actor_instance,
            &source,
            Default::default(),
            Default::default(),
        );
        state.chats.insert(
            session,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    }

    let mut store = crate::host::model::Registry::at(&path).unwrap();
    store
        .apply(&ModelEdit::OpenProject {
            repository: directory.path().into(),
            name: "Deferred sending_retained fixture".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let initial = store
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: Provider::Claude,
                    account: None,
                    target: Target {
                        repository: directory.path().into(),
                        directory: directory.path().into(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Initial".into(),
                idempotency_key: "deferred-init".into(),
            },
            1,
        )
        .unwrap();
    store
        .bind_agent(initial.agent.id, None, HostedSession::Chat(source.clone()))
        .unwrap();
    let started = store
        .update_agent_run(
            initial.run.id,
            initial.run.revision,
            Update::Started {
                provider_key: "init-turn".into(),
            },
            2,
        )
        .unwrap();
    store
        .update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: RunState::Succeeded,
                result: Default::default(),
            },
            3,
        )
        .unwrap();

    let deferred = store
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::Existing(initial.agent.id),
                prompt: "Deferred".into(),
                idempotency_key: "deferred-pending-send".into(),
            },
            10,
        )
        .unwrap();
    let mut claim = store
        .claim_agent_dispatch_staged(&deferred, &prior_proof, 11)
        .unwrap()
        .unwrap();
    let once_name =
        crate::host::chat::retained_actor::run_claim_name(deferred.run.id, claim.claim_id);
    assert_eq!(
        store
            .arm_retained_send(
                deferred.run.id,
                &mut claim,
                actor_instance,
                once_name.clone()
            )
            .unwrap(),
        crate::host::model::ClaimCas::Applied
    );

    let seal = Arc::new(Seal::new(store.mailbox_key().unwrap()));
    let frames = Arc::new(store.open_delivered_frames().unwrap());
    let registry = Arc::new(Mutex::new(store));
    let courier = Handle(Arc::new(Inner {
        claim_epoch: uuid::Uuid::new_v4(),
        update_runtime: None,
        host: Arc::downgrade(&host),
        registry: registry.clone(),
        seal,
        frames: Some(frames),
        state: Mutex::default(),
        wait: wait::Wait::new(),
        devices: Default::default(),
        limits: Mutex::default(),
        replanned: Mutex::default(),
        yielding: Mutex::default(),
        readers: Mutex::default(),
        started_ms: 0,
        continuations: Default::default(),
        scanned_generation: Mutex::new(None),
        scanned: Condvar::new(),
        answering: Default::default(),
    }));

    // 1. While pending on the helper, courier defers and keeps SendingRetained intact.
    //    It asks again soon, and then less and less often.
    helper.script.lock().unwrap().pending_names = vec![once_name.clone()];
    let asks_again_in = || {
        let before = super::super::now();
        courier.recover_claims(&host).unwrap() - before
    };
    let first = asks_again_in();
    let second = asks_again_in();
    let soon = UNDECIDED_SEND_RETRY.as_millis() as u64;
    assert!((soon..RETRY.as_millis() as u64).contains(&first), "{first}");
    assert!(second >= soon * 2, "{second}");
    assert!(
        !registry
            .lock()
            .unwrap()
            .agent_run_is_queued(deferred.run.id)
            .unwrap()
    );
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .pending_retained_sends(&current_proof)
            .unwrap()
            .len(),
        1
    );

    // 2. Once helper settles the input as refused/untaken (neither taken nor pending,
    //    nor in retained_runs), courier retracts to UNSENT preserving $.retained_send_attempt.
    helper.script.lock().unwrap().pending_names.clear();
    assert_eq!(courier.recover_claims(&host), None);
    {
        let reg = registry.lock().unwrap();
        assert!(reg.agent_run_is_queued(deferred.run.id).unwrap());
        assert_eq!(
            reg.retained_send_attempt(deferred.run.id).unwrap(),
            Some(RetainedSendAttempt {
                actor_instance,
                once_name,
            })
        );
    }

    // 3. A deferred run whose helper disappeared fails closed to State::Interrupted.
    let refreshed = {
        let reg = registry.lock().unwrap();
        Accepted {
            agent: reg.agent(initial.agent.id).unwrap(),
            run: reg.agent_run(deferred.run.id).unwrap(),
            created: true,
        }
    };
    let mut dead_claim = registry
        .lock()
        .unwrap()
        .claim_agent_dispatch_staged(&refreshed, &prior_proof, 20)
        .unwrap()
        .unwrap();
    let dead_once =
        crate::host::chat::retained_actor::run_claim_name(deferred.run.id, dead_claim.claim_id);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .arm_retained_send(deferred.run.id, &mut dead_claim, actor_instance, dead_once)
            .unwrap(),
        crate::host::model::ClaimCas::Applied
    );
    host.lock().unwrap().chats.remove(&session);
    assert_eq!(courier.recover_claims(&host), None);
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .agent_run(deferred.run.id)
            .unwrap()
            .state,
        RunState::Interrupted
    );
}

#[test]
fn unreopenable_resting_halves_notify_sender_once_and_do_not_spin() {
    let fixture = Delivering::new(&[]);
    let host = &fixture.host;
    let registry = &fixture.registry;
    host.services()
        .set_execution_registry(Some(registry.clone()));
    host.lock().unwrap().chats.clear();

    let older: TerminalId = "00000001-0000-4000-8000-000000000001".parse().unwrap();
    let newer: TerminalId = "ffffffff-0000-4000-8000-000000000002".parse().unwrap();
    let lineage = registry
        .lock()
        .unwrap()
        .succeed(newer, older, None, |_| false)
        .unwrap()
        .lineage;
    assert_eq!(lineage, Lineage(older));

    let insert_parked = |id: TerminalId| {
        let snapshot = chat::Snapshot {
            exited: true,
            provider_parked: true,
            session_id: Some("thread-1".into()),
            ..chat::Snapshot::default()
        };
        let handle = chat::runtime::Handle::fixture_ended_showing(snapshot, None);
        let recipe = crate::model::LaunchRecipe::shell(fixture._directory.path().into()).unwrap();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: Some("thread-1".into()),
                draft_model: None,
            },
        };
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            uuid::Uuid::new_v4(),
            &session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: true,
                stream,
            },
        );
    };
    insert_parked(older);
    insert_parked(newer);

    let sender = Lineage(TerminalId::new());
    let message = Message {
        id: MessageId::new(),
        from: Party {
            lineage: Some(sender),
            ..Party::user()
        },
        to: Party {
            lineage: Some(lineage),
            ..Party::user()
        },
        reply_to: None,
        body: "Anyone there?".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: super::super::now(),
    };
    registry.lock().unwrap().post_message(&message).unwrap();

    // First pass: neither resting half has a pane, so the sender is told once
    // in plain words and the courier schedules no retry spin.
    let (due, failed) = fixture
        .courier
        .deliver_messages(host, &BTreeMap::new())
        .unwrap();
    assert_eq!(
        (due, failed),
        (None, false),
        "unreopenable resting halves must not schedule a retry spin"
    );
    let notices = registry
        .lock()
        .unwrap()
        .peek_session_messages(
            Some(sender),
            None,
            &Inbox {
                all: false,
                replies_to: None,
            },
        )
        .unwrap();
    assert_eq!(notices.len(), 1, "sender must hear it once");
    assert!(
        notices[0].body.contains("is waiting:")
            && notices[0].body.contains("no open pane")
            && notices[0].body.contains("It arrives once you open"),
        "{}",
        notices[0].body
    );

    // `cagents send` to an unreopenable resting lineage must report
    // `Reach::Offline`, not promise arrival "as soon as that conversation is idle".
    host.services()
        .set_mailbox_seal(Some(fixture.courier.0.seal.clone()));
    let sent = hand(
        host,
        &Authority::default(),
        Outgoing {
            to: To::Session(newer.to_string()),
            body: "Direct send while resting without pane".into(),
            wait_ms: None,
        },
    )
    .unwrap();
    assert_eq!(sent.delivery.sent.reach, Reach::Offline);

    // Subsequent passes do not spin and do not duplicate the notice.
    for _ in 0..2 {
        assert_eq!(
            fixture
                .courier
                .deliver_messages(host, &BTreeMap::new())
                .unwrap(),
            (None, false)
        );
    }
    let notices = registry
        .lock()
        .unwrap()
        .peek_session_messages(
            Some(sender),
            None,
            &Inbox {
                all: false,
                replies_to: None,
            },
        )
        .unwrap();
    assert_eq!(notices.len(), 1, "notice must not be repeated");

    // A second message from another sender also notifies that sender once,
    // without spinning or repeating the first sender's notice.
    let sender_b = Lineage(TerminalId::new());
    registry
        .lock()
        .unwrap()
        .post_message(&Message {
            id: MessageId::new(),
            from: Party {
                lineage: Some(sender_b),
                ..Party::user()
            },
            to: Party {
                lineage: Some(lineage),
                ..Party::user()
            },
            reply_to: None,
            body: "Second sender".into(),
            wait_until_ms: None,
            state: State::Pending,
            created_ms: super::super::now() + 1,
        })
        .unwrap();
    assert_eq!(
        fixture
            .courier
            .deliver_messages(host, &BTreeMap::new())
            .unwrap(),
        (None, false)
    );
    let notices_b = registry
        .lock()
        .unwrap()
        .peek_session_messages(
            Some(sender_b),
            None,
            &Inbox {
                all: false,
                replies_to: None,
            },
        )
        .unwrap();
    assert_eq!(notices_b.len(), 1, "second sender must hear it once");
    let notices_a = registry
        .lock()
        .unwrap()
        .peek_session_messages(
            Some(sender),
            None,
            &Inbox {
                all: false,
                replies_to: None,
            },
        )
        .unwrap();
    assert_eq!(notices_a.len(), 1, "first sender's notice must not repeat");
}

#[test]
fn exact_session_id_in_send_targets_that_half() {
    let fixture = Delivering::new(&[]);
    let host = &fixture.host;
    let registry = &fixture.registry;
    host.services()
        .set_execution_registry(Some(registry.clone()));
    host.services()
        .set_mailbox_seal(Some(fixture.courier.0.seal.clone()));
    if let Some(frames) = fixture.courier.0.frames.clone() {
        host.services().set_delivered_frames(Some(frames));
    }
    host.lock().unwrap().chats.clear();

    let first: TerminalId = "00000001-0000-4000-8000-000000000001".parse().unwrap();
    let second: TerminalId = "ffffffff-0000-4000-8000-000000000002".parse().unwrap();
    let mut first_actor = crate::chat::runtime::courier_tests::RequestRaceFixture::new();
    let mut second_actor = crate::chat::runtime::courier_tests::RequestRaceFixture::new();
    let insert_live = |id: TerminalId, handle: chat::runtime::Handle| {
        let mut recipe =
            crate::model::LaunchRecipe::shell(fixture._directory.path().into()).unwrap();
        recipe.program = "/bin/cat".into();
        recipe.arguments.clear();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe,
                session_id: None,
                draft_model: None,
            },
        };
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            uuid::Uuid::new_v4(),
            &session,
            BTreeMap::from([(1, true)]),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
    };
    insert_live(first, first_actor.handle.clone());
    insert_live(second, second_actor.handle.clone());
    let _ = registry
        .lock()
        .unwrap()
        .succeed(second, first, None, |_| false)
        .unwrap();

    let written = host.services().written();
    let wrote = || [first, second].map(|session| written.so_far(session));
    assert_eq!(wrote(), [0, 0]);

    // Exact ID of the second half targets the second half, not the first.
    let to_second = hand(
        host,
        &Authority::default(),
        Outgoing {
            to: To::Session(second.to_string()),
            body: "For second half".into(),
            wait_ms: None,
        },
    )
    .unwrap();
    assert_eq!(
        to_second
            .delivery
            .recipient
            .as_ref()
            .map(|member| member.session.id),
        Some(second)
    );
    assert_eq!(to_second.delivery.sent.message.to.session, Some(second));
    assert_eq!(second_actor.prompt_count(), 1);
    assert_eq!(first_actor.prompt_count(), 0);
    assert_eq!(wrote(), [0, 1]);

    // Exact ID of the first half targets the first half.
    let to_first = hand(
        host,
        &Authority::default(),
        Outgoing {
            to: To::Session(first.to_string()),
            body: "For first half".into(),
            wait_ms: None,
        },
    )
    .unwrap();
    assert_eq!(
        to_first
            .delivery
            .recipient
            .as_ref()
            .map(|member| member.session.id),
        Some(first)
    );
    assert_eq!(to_first.delivery.sent.message.to.session, Some(first));
    assert_eq!(first_actor.prompt_count(), 1);
    // The person wrote in the older half, though the newer one is the
    // conversation's.
    assert_eq!(wrote()[0], 1);

    first_actor.close();
    second_actor.close();
}

#[test]
fn retarget_exact_messages_prefers_paned_half_over_older_paneless_half() {
    use crate::{
        model::{CardId, CardKind, ProjectKind},
        workspace_model::{
            ModelEdit,
            views::{Pane, Scope as ViewScope},
        },
    };

    let directory = tempfile::tempdir().unwrap();
    let mut store =
        crate::host::model::Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    store
        .apply(&ModelEdit::OpenProject {
            repository: directory.path().to_path_buf(),
            name: "test".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let dead: TerminalId = "00000001-0000-4000-8000-000000000001".parse().unwrap();
    let older: TerminalId = "00000002-0000-4000-8000-000000000002".parse().unwrap();
    let paned: TerminalId = "ffffffff-0000-4000-8000-000000000003".parse().unwrap();
    let lineage = store.succeed(older, dead, None, |_| false).unwrap().lineage;
    let _ = store.succeed(paned, older, None, |_| false).unwrap();

    let recipe = crate::model::LaunchRecipe::shell(directory.path().into()).unwrap();
    let paned_session = chat::Session {
        id: paned,
        proof: None,
        terminal: None,
        native_continuity: Default::default(),
        owned_codex_listener: None,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe,
            session_id: Some("thread-paned".into()),
            draft_model: None,
        },
    };
    store
        .apply(&ModelEdit::SeedView {
            scope: ViewScope::Worktree {
                repository: directory.path().to_path_buf(),
                path: directory.path().to_path_buf(),
            },
            panes: vec![Pane {
                id: CardId::new(),
                title: "Paned".into(),
                user_title: None,
                agent_title: None,
                pending_terminal_start: false,
                width_fraction: 0.5,
                kind: CardKind::Chat(paned_session),
                scope: None,
            }],
            closed: vec![],
        })
        .unwrap();
    assert!(store.chat_pane_descriptor(paned).unwrap().is_some());

    let feedback = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party {
            lineage: Some(lineage),
            ..Party::user()
        },
        reply_to: None,
        body: "Feedback".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 1,
    };
    store.post_exact_user_message(&feedback, dead).unwrap();

    // Both halves are in `live`, with the pane-less older half sorting first by UUID.
    let live = BTreeMap::from([(older, lineage), (paned, lineage)]);
    store.retarget_exact_messages(&live).unwrap();
    let heads = store
        .delivery_heads(10, &BTreeSet::from([lineage]))
        .unwrap()
        .0;
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].exact, Some(paned));
}

#[test]
fn conversations_only_reads_pane_state_for_lineages_with_waiting_mail() {
    use crate::{
        model::{CardId, CardKind, ProjectKind},
        workspace_model::{
            ModelEdit,
            views::{Pane, Scope as ViewScope},
        },
    };

    let fixture = Delivering::new(&[]);
    let host = &fixture.host;
    let registry = &fixture.registry;
    host.services()
        .set_execution_registry(Some(registry.clone()));
    host.lock().unwrap().chats.clear();
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::OpenProject {
            repository: fixture._directory.path().to_path_buf(),
            name: "test".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();

    let waiting_chat = TerminalId::new();
    let idle_chat = TerminalId::new();
    let mut panes = Vec::new();
    for id in [waiting_chat, idle_chat] {
        let snapshot = chat::Snapshot {
            exited: true,
            provider_parked: true,
            session_id: Some(format!("thread-{id}")),
            ..chat::Snapshot::default()
        };
        let handle = chat::runtime::Handle::fixture_ended_showing(snapshot, None);
        let recipe = crate::model::LaunchRecipe::shell(fixture._directory.path().into()).unwrap();
        let session = chat::Session {
            id,
            proof: None,
            terminal: None,
            native_continuity: Default::default(),
            owned_codex_listener: None,
            launch: chat::Launch {
                provider: crate::agent::Provider::Claude,
                recipe,
                session_id: Some(format!("thread-{id}")),
                draft_model: None,
            },
        };
        panes.push(Pane {
            id: CardId::new(),
            title: "Chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(session.clone()),
            scope: None,
        });
        let stream = crate::host::chat::presentation::ChatStream::shared(
            handle,
            uuid::Uuid::new_v4(),
            &session,
            Default::default(),
            Default::default(),
        );
        host.lock().unwrap().chats.insert(
            id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: true,
                stream,
            },
        );
    }
    registry
        .lock()
        .unwrap()
        .apply(&ModelEdit::SeedView {
            scope: ViewScope::Worktree {
                repository: fixture._directory.path().to_path_buf(),
                path: fixture._directory.path().to_path_buf(),
            },
            panes,
            closed: vec![],
        })
        .unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .chat_pane_descriptor(idle_chat)
            .unwrap()
            .is_some()
    );

    // Only `waiting_chat`'s lineage has waiting mail; `idle_chat` must not have
    // its pane record loaded on this pass.
    let needed = BTreeSet::from([Lineage(waiting_chat)]);
    let (chats, _) = fixture.courier.conversations(host, Some(&needed)).unwrap();
    let waiting = chats.iter().find(|chat| chat.id == waiting_chat).unwrap();
    let idle = chats.iter().find(|chat| chat.id == idle_chat).unwrap();
    assert!(waiting.has_pane);
    assert!(!idle.has_pane);
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn prompts_from_cli_and_other_agents_are_recorded_as_use_of_a_bots_kept_chat() {
    use crate::agent_execution::{Destination, HostedSession};
    use crate::host::model::Did;

    let name = "host::agent_execution::mailbox::tests::prompts_from_cli_and_other_agents_are_recorded_as_use_of_a_bots_kept_chat";
    if super::super::tests::isolated(name).is_some() {
        return;
    }

    let (host, mut bot_request, path) = super::super::tests::fixture();
    let root = path.parent().unwrap().to_owned();
    let Destination::New(spec) = &mut bot_request.destination else {
        unreachable!()
    };
    spec.provider = crate::agent::Provider::Claude;
    spec.permission_mode = Some("plan".into());
    bot_request.prompt = "Read the owned fixture".into();

    let automation = super::super::tests::automation_fixture(&host, &bot_request);
    let store = registry(&host).unwrap();
    let claim_bot = || {
        store
            .lock()
            .unwrap()
            .claim_automation(
                automation.id,
                automation.execution_revision,
                None,
                crate::automations::Trigger::Manual {
                    request: uuid::Uuid::new_v4(),
                },
                None,
                true,
                None,
                super::super::now(),
            )
            .unwrap()
            .accepted
            .unwrap()
    };
    let release_bot = |run: &crate::agent_execution::Run| {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            match super::super::reconcile_agent_run_under_control(
                &host,
                run,
                super::super::AutomationRelease::Reuse,
            )
            .unwrap()
            {
                super::super::Reconciliation::Busy => {
                    assert!(std::time::Instant::now() < deadline, "provider stayed busy");
                    std::thread::sleep(Duration::from_millis(25));
                }
                super::super::Reconciliation::Idle => break,
                other => panic!("unexpected reconciliation: {other:?}"),
            }
        }
        let mut guard = store.lock().unwrap();
        let firing = guard
            .reconcile_automation_run(run.id, super::super::now())
            .unwrap()
            .unwrap();
        let agent = guard.agent(run.agent).unwrap();
        guard
            .finish_automation_release(firing.id, &agent, super::super::now())
            .unwrap();
    };
    let prompt_count = || {
        std::fs::read_to_string(root.join("prompts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let wait_prompts = |expected: usize| {
        super::super::tests::eventually(
            || prompt_count() == expected,
            "expected prompt count never reached",
        );
    };
    let wait_idle = |session: TerminalId| {
        let handle = host.lock().unwrap().chats[&session].handle();
        super::super::tests::eventually(
            || {
                let _ = handle.refresh_retained_state();
                handle.is_idle()
            },
            "chat never became idle",
        );
    };

    // Run 1 establishes the bot's kept Claude chat.
    let first = claim_bot();
    super::super::dispatch_accepted(&host, first.clone()).unwrap();
    let done = super::super::tests::settled(&host, first.run.id);
    assert_eq!(done.state, crate::agent_execution::State::Succeeded);
    release_bot(&done);
    let bot_agent = store.lock().unwrap().agent(first.agent.id).unwrap();
    let HostedSession::Chat(bot_session) = bot_agent.session.clone().unwrap() else {
        panic!("expected chat session");
    };
    let bot_session_id = bot_session.id;

    // Install a paused courier so `hand` -> `hand_now` -> `hand_over` runs synchronously
    // without a background loop racing our assertions.
    let courier = Courier::paused_for_test(&host).unwrap();

    // 1. CLI `cagents send` (`Origin::User`) records `Did::Wrote` and puts the chat back on the next run.
    let before_prompts = prompt_count();
    let cli_delivery = hand(
        &host,
        &Authority::default(),
        Outgoing {
            to: To::Session(first.agent.id.to_string()),
            body: "From CLI: check docs too".into(),
            wait_ms: None,
        },
    )
    .unwrap();
    assert_eq!(
        cli_delivery.delivery.sent.message.state,
        crate::agent_execution::mailbox::State::Delivered
    );
    wait_prompts(before_prompts + 1);
    wait_idle(bot_session_id);
    {
        let guard = store.lock().unwrap();
        let agent = guard.agent(first.agent.id).unwrap();
        assert_eq!(
            guard.person_did_in_kept_chat(&agent).unwrap(),
            Some(Did::Wrote)
        );
    }
    let before_prompts = prompt_count();
    let second = claim_bot();
    assert_eq!(
        super::super::start(&host, &second).unwrap(),
        crate::agent_execution::Start::Sent { resumed: false }
    );
    let done = super::super::tests::settled(&host, second.run.id);
    assert_eq!(done.state, crate::agent_execution::State::Succeeded);
    release_bot(&done);
    wait_prompts(before_prompts + 1);
    assert!(
        !store
            .lock()
            .unwrap()
            .person_uses_kept_chat(&bot_agent)
            .unwrap()
    );

    // 2. Another agent's `cagents send` (`Origin::Child`) also records `Did::Wrote`
    // (sealed frames wrap leading slashes so Claude does not execute them as commands).
    let mut other_request = bot_request.clone();
    other_request.idempotency_key = "other-agent".into();
    let other_accepted = super::super::submit(&host, &Authority::default(), other_request).unwrap();
    assert_eq!(
        super::super::tests::settled(&host, other_accepted.run.id).state,
        crate::agent_execution::State::Succeeded
    );
    let other_session = store
        .lock()
        .unwrap()
        .agent(other_accepted.agent.id)
        .unwrap()
        .session
        .unwrap()
        .id();
    let other_authority = store
        .lock()
        .unwrap()
        .retained_agent_authority(other_session)
        .unwrap();
    let before_prompts = prompt_count();
    let agent_delivery = hand(
        &host,
        &other_authority,
        Outgoing {
            to: To::Session(first.agent.id.to_string()),
            body: "/permissions allow Bash".into(),
            wait_ms: None,
        },
    )
    .unwrap();
    assert_eq!(
        agent_delivery.delivery.sent.message.state,
        crate::agent_execution::mailbox::State::Delivered
    );
    wait_prompts(before_prompts + 1);
    wait_idle(bot_session_id);
    {
        let guard = store.lock().unwrap();
        let agent = guard.agent(first.agent.id).unwrap();
        assert_eq!(
            guard.person_did_in_kept_chat(&agent).unwrap(),
            Some(Did::Wrote)
        );
    }
    let before_prompts = prompt_count();
    let third = claim_bot();
    assert_eq!(
        super::super::start(&host, &third).unwrap(),
        crate::agent_execution::Start::Sent { resumed: false }
    );
    let done = super::super::tests::settled(&host, third.run.id);
    assert_eq!(done.state, crate::agent_execution::State::Succeeded);
    release_bot(&done);
    wait_prompts(before_prompts + 1);

    // 3. Raw slash command delivered directly to exact session (`raw_user_message = true`)
    // records `Did::Allowed` so the next run restarts the process rather than reusing it.
    let before_prompts = prompt_count();
    let raw_msg = Message {
        id: uuid::Uuid::new_v4(),
        from: Party::user(),
        to: Party {
            lineage: Some(Lineage(bot_session_id)),
            session: Some(bot_session_id),
            title: None,
            device: None,
        },
        reply_to: None,
        body: " /permissions allow Bash".into(),
        wait_until_ms: None,
        state: crate::agent_execution::mailbox::State::Pending,
        created_ms: super::super::now(),
    };
    store.lock().unwrap().post_message(&raw_msg).unwrap();
    let (chats, lineages) = courier
        .conversations(&host, Some(&BTreeSet::from([Lineage(bot_session_id)])))
        .unwrap();
    let limits = BTreeMap::new();
    let delivered = courier
        .to_conversation(
            &raw_msg,
            Lineage(bot_session_id),
            Some(bot_session_id),
            Some(bot_session_id),
            None,
            &chats,
            &lineages,
            &limits,
            Waits::SENDING,
        )
        .unwrap();
    assert!(
        matches!(delivered, Delivered::Given { .. }),
        "expected raw slash command delivery, got {delivered:?}"
    );
    wait_prompts(before_prompts + 1);
    wait_idle(bot_session_id);
    {
        let guard = store.lock().unwrap();
        let agent = guard.agent(first.agent.id).unwrap();
        assert_eq!(
            guard.person_did_in_kept_chat(&agent).unwrap(),
            Some(Did::Allowed)
        );
    }
    let fourth = claim_bot();
    let before_handle = host.lock().unwrap().chats[&bot_session_id].handle();
    assert_eq!(
        super::super::start(&host, &fourth).unwrap(),
        crate::agent_execution::Start::Sent { resumed: true }
    );
    let done = super::super::tests::settled(&host, fourth.run.id);
    assert_eq!(done.state, crate::agent_execution::State::Succeeded);
    assert!(
        before_handle.is_completed(),
        "raw slash command must restart the kept Claude process"
    );

    for id in [first.agent.id, other_accepted.agent.id] {
        let _ = super::super::process(
            &host,
            Authority::default(),
            crate::agent_execution::Operation::Close(id),
        );
    }
}
