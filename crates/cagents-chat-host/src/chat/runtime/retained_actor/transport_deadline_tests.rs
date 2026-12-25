//! Exercise real retained call/adoption paths against a full kernel backlog.
use super::*;

#[test]
fn retained_call_and_adoption_bound_the_connect_phase_without_disturbing_owner() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let listener = crate::descriptor::bind(&socket).unwrap();
    assert_eq!(
        unsafe { libc::listen(listener.as_raw_fd(), crate::descriptor::ONE_PENDING_BACKLOG) },
        0
    );
    let original = UnixStream::connect(&socket).unwrap();
    let mut actor = RemoteActor::fixture();
    let remote = Arc::get_mut(&mut actor.0).unwrap();
    remote.socket = socket.clone();
    remote.identity.record.boot = crate::daemon::read_boot_id().unwrap();
    remote
        .identity
        .record
        .build
        .as_mut()
        .unwrap()
        .capabilities
        .push(CAPABILITY.into());
    let source = remote.source.clone();
    let record = remote.identity.record.clone();
    let proof = remote.proof.clone();
    for close_only in [false, true] {
        let start = Instant::now();
        let error = RemoteActor::adopt_at_until(
            &record,
            source.clone(),
            proof.clone(),
            close_only,
            &socket,
            start + Duration::from_millis(80),
            |_| {},
        )
        .err()
        .expect("full backlog must refuse adoption");
        assert!(error.contains("deadline expired"), "{error}");
        let method = if close_only { "attach_close" } else { "attach" };
        assert!(error.contains(&format!("`{method}` request")), "{error}");
        // Sooner than the socket timeout an ignored deadline would fall back to.
        assert!(start.elapsed() < TIMEOUT);
    }
    let start = Instant::now();
    let error = actor
        .call_until::<Value>("state", json!([0]), start + Duration::from_millis(80))
        .unwrap_err();
    // The diagnostic names the interrupted request rather than calling every
    // call an inspection.
    assert!(error.contains("deadline expired"), "{error}");
    assert!(error.contains("`state` request"), "{error}");
    assert!(!error.contains("inspection"), "{error}");
    assert!(start.elapsed() < TIMEOUT);
    let (_accepted, _) = crate::descriptor::accept(&listener).unwrap();
    assert!(original.peer_addr().is_ok());
    assert_eq!(actor.identity().record, record);
}

/// A fixture proxy for a helper at `socket` that sends its transcript in the
/// binary codec, as current helpers do, reporting what it notifies.
fn binary_reader(socket: PathBuf) -> (RemoteActor, crossbeam_channel::Receiver<Update>) {
    let mut actor = RemoteActor::fixture_at(socket);
    let (notified, notifications) = crossbeam_channel::unbounded();
    let remote = Arc::get_mut(&mut actor.0).unwrap();
    remote.notify = Arc::new(move |update| {
        let _ = notified.send(update);
    });
    remote.binary_codec.set(true).unwrap();
    (actor, notifications)
}

#[test]
fn a_transcript_read_survives_a_connection_the_live_helper_broke_off() {
    use crate::terminal_ipc::ServerResponse;
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let (actor, _notifications) = binary_reader(socket);
    let chat_id = actor.0.source.id;
    let helper = thread::spawn(move || {
        // The first connection ends before its answer, as when the helper
        // gives up sending to a reader that a loaded computer kept waiting.
        let (first, _) = crate::descriptor::accept(&listener).unwrap();
        deadline_io::receive_until::<Invocation>(&first, Instant::now() + TIMEOUT).unwrap();
        drop(first);
        let (second, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation =
            deadline_io::receive_until(&second, Instant::now() + TIMEOUT).unwrap();
        assert_eq!(request.method, "presentation_binary");
        deadline_io::send_binary_until(
            &second,
            &Ok::<_, String>(Box::new(ServerResponse::ChatSnapshot {
                chat_id,
                snapshot: None,
            })),
            Instant::now() + TIMEOUT,
        )
        .unwrap();
    });
    let response = actor.presentation_wire(chat_id, Some(1)).unwrap();
    helper.join().unwrap();
    assert!(matches!(
        response.decode().unwrap(),
        ServerResponse::ChatSnapshot { snapshot: None, .. }
    ));
    assert_eq!(*actor.0.reread_at.lock().unwrap(), None);
}

#[test]
fn a_contended_legacy_delta_is_repaired_for_each_reader_without_a_new_generation() {
    use crate::agent_execution::mailbox::{DeliveredFrames, FramedPrompt, Message, Party, State};
    use crate::chat::presentation::{ItemChange, Presentation};
    use crate::terminal_ipc::ServerResponse;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let (actor, notifications) = binary_reader(socket);
    let chat_id = actor.0.source.id;
    let path = directory.path().join("receipts.sqlite3");
    File::create(&path).unwrap();
    let receipts = DeliveredFrames::open(&path, Duration::from_secs(1)).unwrap();
    let seal = Seal::new([4; 32]);
    let message = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party::user(),
        reply_to: None,
        body: "Release approved.".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 0,
    };
    let later = Message {
        id: crate::model::MessageId::new(),
        body: "Deploy finished.".into(),
        ..message.clone()
    };
    let framed = FramedPrompt::batch([&message], 0);
    let framed_later = FramedPrompt::batch([&later], 0);
    for framed in [&framed, &framed_later] {
        receipts
            .record(chat_id, &framed.evidence(&seal, chat_id))
            .unwrap();
    }
    let recognizer = Arc::new(receipts.recognizer(&seal, vec![chat_id]));
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let echo = |id: &str, text: String| chat::Item {
        id: id.into(),
        role: chat::Role::User,
        content: chat::ItemContent::Text {
            text,
            thinking: false,
            phase: chat::Phase::Final,
        },
        started_at: None,
        at: None,
    };
    let item = echo("courier-echo", framed.text);
    let later_item = echo("courier-echo-later", framed_later.text);
    let proxy = actor.clone();
    let helper = thread::spawn(move || {
        for after in [Some(1), Some(2), None, None, Some(4)] {
            let (socket, _) = crate::descriptor::accept(&listener).unwrap();
            let request: Invocation =
                deadline_io::receive_until(&socket, Instant::now() + TIMEOUT).unwrap();
            assert_eq!(request.method, "presentation_binary");
            assert_eq!(request.args[2], json!(after));
            if after == Some(1) {
                // Workspace authority can return while a transcript read is
                // already underway on an adopted helper.
                proxy.open_mailbox_frames(recognizer.clone());
            }
            let response = match after {
                Some(1) => ServerResponse::ChatUpdate {
                    chat_id,
                    update: Presentation {
                        base_generation: 1,
                        file_changes_unchanged: true,
                        metadata: Snapshot {
                            generation: 2,
                            ..Default::default()
                        },
                        order: vec![item.id.clone()],
                        changes: vec![ItemChange::Replace(item.clone())],
                        children: Vec::new(),
                    },
                },
                // A later prompt arrives while the first waits out its retry.
                Some(2) => ServerResponse::ChatUpdate {
                    chat_id,
                    update: Presentation {
                        base_generation: 2,
                        file_changes_unchanged: true,
                        metadata: Snapshot {
                            generation: 3,
                            ..Default::default()
                        },
                        order: vec![item.id.clone(), later_item.id.clone()],
                        changes: vec![
                            ItemChange::Replace(item.clone()),
                            ItemChange::Replace(later_item.clone()),
                        ],
                        children: Vec::new(),
                    },
                },
                None => ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(Snapshot {
                        generation: 3,
                        items: vec![Arc::new(item.clone()), Arc::new(later_item.clone())],
                        ..Default::default()
                    }),
                },
                _ => ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
            };
            deadline_io::send_binary_until(
                &socket,
                &Ok::<_, String>(Box::new(response)),
                Instant::now() + TIMEOUT,
            )
            .unwrap();
        }
    });
    let read = |after| {
        actor
            .presentation_wire(chat_id, after)
            .unwrap()
            .decode()
            .unwrap()
    };
    let ServerResponse::ChatUpdate { update, .. } = read(Some(1)) else {
        panic!("expected the unclassified delta while the receipts are locked");
    };
    let raw = update
        .apply(&Snapshot {
            generation: 1,
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        raw.items[0].content,
        chat::ItemContent::Text { .. }
    ));
    writer.execute_batch("ROLLBACK").unwrap();
    // During the cooldown the waiting prompt stays as it was, but a new one
    // is looked up at once rather than shown raw until the retry.
    let ServerResponse::ChatUpdate { update, .. } = read(Some(2)) else {
        panic!("expected the delta during the cooldown");
    };
    let cooled = update.apply(&raw).unwrap();
    assert!(matches!(
        cooled.items[0].content,
        chat::ItemContent::Text { .. }
    ));
    assert!(matches!(&cooled.items[1].content,
        chat::ItemContent::Delivery { body, .. } if body == "Deploy finished."));
    let due = actor
        .0
        .reread_at
        .lock()
        .unwrap()
        .expect("receipt retry was scheduled");
    assert!(
        due <= Instant::now(),
        "a successful lookup left a retry on cooldown"
    );
    actor.ask_for_due_reread();
    assert!(matches!(notifications.try_recv(), Ok(Update::Presentation)));

    for after in [cooled.generation, 1] {
        let ServerResponse::ChatSnapshot {
            snapshot: Some(repaired),
            ..
        } = read(Some(after))
        else {
            panic!("expected the full repaired snapshot");
        };
        assert_eq!(repaired.generation, cooled.generation);
        assert!(matches!(&repaired.items[0].content,
            chat::ItemContent::Delivery { body, .. } if body == "Release approved."));
        assert!(matches!(&repaired.items[1].content,
            chat::ItemContent::Delivery { body, .. } if body == "Deploy finished."));
    }
    assert!(matches!(
        read(Some(4)),
        ServerResponse::ChatSnapshot { snapshot: None, .. }
    ));
    assert_eq!(*actor.0.reread_at.lock().unwrap(), None);
    helper.join().unwrap();
}

#[test]
fn a_transcript_read_the_live_helper_never_answers_asks_the_reader_to_read_again() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    // The helper is alive and takes the request, but never answers it.
    let _listener = crate::descriptor::bind(&socket).unwrap();
    let (actor, notifications) = binary_reader(socket);
    let failure = actor
        .presentation_by(
            actor.0.source.id,
            None,
            Instant::now() + Duration::from_millis(200),
        )
        .unwrap_err();
    assert!(failure.transient);
    assert!(
        failure
            .message
            .starts_with(chat::failure::actor_transport::DEADLINE),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("`presentation_binary` request"),
        "{}",
        failure.message
    );
    // The reader is asked to read again once the retry is due, and only
    // once.
    let due = actor
        .0
        .reread_at
        .lock()
        .unwrap()
        .expect("a read again is due");
    assert!(due > Instant::now() + PRESENTATION_RETRY / 2);
    actor.ask_for_due_reread();
    assert!(notifications.try_recv().is_err(), "asked before it was due");
    *actor.0.reread_at.lock().unwrap() = Some(Instant::now());
    assert_eq!(actor.retry_after(false), Some(Duration::ZERO));
    actor.ask_for_due_reread();
    assert!(matches!(notifications.try_recv(), Ok(Update::Presentation)));
    actor.ask_for_due_reread();
    assert!(notifications.try_recv().is_err());
    assert_eq!(*actor.0.reread_at.lock().unwrap(), None);
}

#[test]
fn a_transcript_read_from_a_helper_that_is_gone_is_not_retried() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let _listener = crate::descriptor::bind(&socket).unwrap();
    let (mut actor, notifications) = binary_reader(socket);
    // Another process now has the holder's process ID.
    Arc::get_mut(&mut actor.0)
        .unwrap()
        .identity
        .record
        .holder
        .start += 1;
    let started = Instant::now();
    let failure = actor
        .presentation_by(actor.0.source.id, None, started + Duration::from_secs(10))
        .unwrap_err();
    assert!(!failure.transient, "{}", failure.message);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(*actor.0.reread_at.lock().unwrap(), None);
    assert!(notifications.try_recv().is_err());
}

#[test]
fn a_changed_files_query_survives_a_connection_the_live_helper_broke_off() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let (actor, _notifications) = binary_reader(socket);
    let query = chat::Command::LoadFileChanges {
        request_id: 1,
        after: None,
    };
    let helper = thread::spawn(move || {
        let (first, _) = crate::descriptor::accept(&listener).unwrap();
        deadline_io::receive_until::<Invocation>(&first, Instant::now() + TIMEOUT).unwrap();
        drop(first);
        let (second, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation =
            deadline_io::receive_until(&second, Instant::now() + TIMEOUT).unwrap();
        assert_eq!(request.method, "file_query");
        deadline_io::send_until(
            &second,
            &Ok::<Value, String>(Value::Null),
            Instant::now() + TIMEOUT,
        )
        .unwrap();
    });
    assert!(actor.file_query(&query).unwrap().is_none());
    helper.join().unwrap();
}

#[test]
fn a_changed_files_query_the_live_helper_never_answers_fails_without_rereading_the_transcript() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let _listener = crate::descriptor::bind(&socket).unwrap();
    let (actor, notifications) = binary_reader(socket);
    let failure = actor
        .file_query_by(
            &chat::Command::LoadFileChanges {
                request_id: 1,
                after: None,
            },
            Instant::now() + Duration::from_millis(200),
        )
        .unwrap_err();
    assert!(failure.transient);
    assert!(
        failure.message.contains("`file_query` request"),
        "{}",
        failure.message
    );
    // Only the panel that asked shows this failure.
    assert_eq!(*actor.0.reread_at.lock().unwrap(), None);
    assert!(notifications.try_recv().is_err());
}

/// The courier waits for a stalled helper's admission no longer than it was
/// told to, and hears the outcome later, as it does a late answer.
#[test]
fn a_stalled_helper_admission_returns_within_the_courier_wait() {
    use crate::chat::runtime::handle::RetainedInputOutcome;
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    // The helper is alive and takes the input, but has yet to answer it.
    let _listener = crate::descriptor::bind(&socket).unwrap();
    let actor = RemoteActor::fixture_at(socket);
    let wait = Duration::from_millis(200);
    let began = Instant::now();
    let answer = actor
        .begin_courier_prompt(
            "into the turn".into(),
            crate::chat::runtime::CourierEntry::Steer,
            None,
            Vec::new(),
            wait,
        )
        .unwrap();
    assert!(
        began.elapsed() < wait + Duration::from_millis(800),
        "{:?}",
        began.elapsed()
    );
    assert!(!answer.admitted());
    // It has its place in the helper's order already: a later input waits
    // for it rather than overtaking it.
    assert_eq!(actor.pending_inputs().len(), 1);
    assert_eq!(answer.within(Duration::ZERO), None);
    // The helper settles the input in the end: the courier hears that.
    actor.settle_input_fixture(RetainedInputOutcome::Acknowledged(Ok(())));
    assert_eq!(answer.within(TIMEOUT * 3), Some(Ok(())));
}

/// A helper that refuses the input as it is admitted, within the wait, is
/// answered at once.
#[test]
fn a_helper_that_refuses_admission_within_the_wait_refuses_the_courier() {
    let mut actor = RemoteActor::fixture();
    Arc::get_mut(&mut actor.0).unwrap().close_only = true;
    let refused = actor
        .begin_courier_prompt(
            "into the turn".into(),
            crate::chat::runtime::CourierEntry::Steer,
            None,
            Vec::new(),
            Duration::from_secs(2),
        )
        .err();
    assert!(
        matches!(refused, Some(Rejection::Refused(_))),
        "{refused:?}"
    );
}

/// A send that panics leaves its input for the pump to settle, as a failed
/// call does, rather than fencing every later input for good.
#[test]
fn a_retained_input_whose_send_panics_is_left_for_the_pump_to_settle() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let _listener = crate::descriptor::bind(&socket).unwrap();
    let actor = RemoteActor::fixture_at(socket);
    let reserved = actor
        .reserve_input(
            InputPayload::IdlePrompt {
                text: "into the turn".into(),
                steer: true,
            },
            Duration::ZERO,
        )
        .unwrap();
    let identity = reserved.identity.clone();
    let unsent = |actor: &RemoteActor| {
        actor
            .0
            .uncertain_input
            .lock()
            .unwrap()
            .as_ref()
            .filter(|uncertain| uncertain.identity == identity)
            .map(|uncertain| uncertain.retransmit.is_none())
    };
    assert_eq!(unsent(&actor), Some(true));
    PANIC_SEND.set(true);
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        actor.send_reserved(reserved)
    }));
    assert!(unwound.is_err());
    // Still fenced, but now as one the pump asks the helper about again.
    assert_eq!(unsent(&actor), Some(false));
}

#[test]
fn a_chat_another_version_presents_stays_in_sight() {
    use crate::chat::{
        Item, ItemContent, Phase, Role,
        presentation::{ItemChange, Presentation},
        subject::UNREAD_ITEM,
    };
    use crate::terminal_ipc::ServerResponse;
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("actor");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let actor = RemoteActor::fixture_at(socket);
    let chat_id = actor.0.source.id;

    let said = |id: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: "Done.".into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    };
    let at = |generation| Snapshot {
        generation,
        ..Default::default()
    };
    let change = |base: u64, order: &[&str], change: Item| {
        json!(ServerResponse::ChatUpdate {
            chat_id,
            update: Presentation {
                base_generation: base,
                file_changes_unchanged: true,
                metadata: at(base + 1),
                order: order.iter().map(|&id| id.to_owned()).collect(),
                changes: vec![ItemChange::Replace(change)],
                children: Vec::new(),
            },
        })
    };
    let hologram = json!({"Hologram": {"depth": 3}});
    let mut drawn = change(1, &["first", "drawn"], said("drawn"));
    drawn["chat_update"]["update"]["changes"][0]["Replace"]["content"] = hologram.clone();
    let mut all = json!(ServerResponse::ChatSnapshot {
        chat_id,
        snapshot: Some(Snapshot {
            items: vec![Arc::new(said("first")), Arc::new(said("drawn"))],
            ..at(2)
        }),
    });
    all["chat_snapshot"]["snapshot"]["items"][1]["content"] = hologram;
    let last = change(2, &["first", "drawn", "last"], said("last"));

    let helper = thread::spawn(move || {
        for (method, args, answer) in [
            (
                "presentation_codec",
                json!([crate::terminal_ipc::PROTOCOL_VERSION]),
                json!(false),
            ),
            ("presentation", json!([chat_id, 1]), drawn),
            ("presentation", json!([chat_id, null]), all),
            ("presentation", json!([chat_id, 2]), last),
            ("presentation", json!([chat_id, 3]), Value::Null),
        ] {
            let (socket, _) = crate::descriptor::accept(&listener).unwrap();
            let request: Invocation =
                deadline_io::receive_until(&socket, Instant::now() + TIMEOUT).unwrap();
            assert_eq!((request.method.as_str(), request.args), (method, args));
            deadline_io::send_until(&socket, &Ok::<_, String>(answer), Instant::now() + TIMEOUT)
                .unwrap();
        }
    });
    let read = |after| {
        actor
            .presentation_wire(chat_id, after)
            .unwrap()
            .decode()
            .unwrap()
    };
    let ServerResponse::ChatSnapshot {
        snapshot: Some(shown),
        ..
    } = read(Some(1))
    else {
        panic!("a change nobody can read was not asked for as a whole");
    };
    assert_eq!(*shown.items[0], said("first"));
    assert!(matches!(
        &shown.items[1].content,
        ItemContent::Text { text, .. } if text == UNREAD_ITEM
    ));
    // Later changes name the message that couldn't be read, too.
    let ServerResponse::ChatUpdate { update, .. } = read(Some(2)) else {
        panic!("a change that reads whole was not passed on");
    };
    let shown = update.apply(&shown).unwrap();
    assert_eq!(shown.items.len(), 3);
    assert!(matches!(
        read(Some(3)),
        ServerResponse::ChatSnapshot { snapshot: None, .. }
    ));
    helper.join().unwrap();
}
