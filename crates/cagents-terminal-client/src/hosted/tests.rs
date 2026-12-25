mod device_identity_tests;
mod explicit_authority_tests;
mod input_rejection_tests;
mod leaving_tests;
mod typing_tests;

mod reconnect_publication {
    use super::*;

    fn reveal(visibility: TerminalVisibility) {
        let published = HostedPublishedState::new(None, true, Arc::new(|_| {}));
        let grid = |generation| RenderSnapshot {
            generation,
            columns: 1,
            rows: 1,
            ..RenderSnapshot::empty()
        };
        assert!(published.apply(TerminalSnapshot::full(&grid(100))));
        if visibility == TerminalVisibility::Hibernated {
            published.hibernate();
        } else {
            published.set_visibility(visibility);
        }
        assert_eq!(published.snapshot_cursor(), SUPPRESS_GRID_REPLAY);
        assert!(!published.needs_snapshot(101, false));
        published.set_visible(true);
        assert!(published.needs_snapshot(101, false));
        assert!(!published.needs_snapshot(101, true));
        assert!(published.apply(TerminalSnapshot::full(&grid(99))));
        assert_eq!(published.frame().generation, 100);
        for generation in [101, 102, 103] {
            assert!(published.needs_snapshot(generation, false));
            assert!(published.apply(TerminalSnapshot::full(&grid(generation))));
            assert_eq!(published.frame().generation, generation);
            assert!(!published.needs_snapshot(generation, false));
        }
    }

    #[test]
    fn a_hidden_reconnect_only_rearms_output_until_an_explicit_conversation_read() {
        let published = HostedPublishedState::new(None, true, Arc::new(|_| {}));
        published.set_visibility(TerminalVisibility::Hidden);
        published.output_observation.lock().unwrap().epoch = 8;
        let id = TerminalId::new();
        assert_eq!(
            restored_output_observation(&published, id),
            Some(ClientRequest::TerminalAcknowledge {
                terminal_id: id,
                epoch: 8
            }),
        );
        let connected_at = Instant::now();
        let previous =
            ClientCommand::AcknowledgeConversation(connected_at - Duration::from_millis(1));
        let current = ClientCommand::AcknowledgeConversation(connected_at);
        assert!(!previous.belongs_to_connection(connected_at));
        assert!(current.belongs_to_connection(connected_at));
        assert_eq!(
            current.into_request(id),
            ClientRequest::ChatAcknowledge {
                chat_id: id,
                epoch: 1
            },
        );
    }

    #[test]
    fn hidden_reveal_preserves_the_finite_publication_watermark() {
        reveal(TerminalVisibility::Hidden);
    }

    #[test]
    fn hibernated_reveal_preserves_the_finite_publication_watermark() {
        reveal(TerminalVisibility::Hibernated);
    }
}

use std::os::unix::net::UnixListener;

use cagents::{
    model::LaunchRecipe,
    terminal::ipc::{TerminalDescriptor, read_frame, write_frame},
    test_fixture::terminal::{accept_connection, proof},
};

use super::*;
#[test]
fn a_terminal_keeps_its_worker_until_another_daemon_takes_over() {
    let state = HostedPublishedState::new(None, true, Arc::new(|_| {}));
    let unsaid = || state.worker_unsaid.load(Ordering::Acquire);
    let original = uuid::Uuid::new_v4();
    let other = uuid::Uuid::new_v4();
    assert!(state.follow(&run("daemon", 1)));
    assert!(!unsaid(), "there is no earlier program to mistake it for");
    assert_eq!(state.observe_worker(uuid::Uuid::nil()), SeenWorker::Invalid);
    assert_eq!(state.observe_worker(original), SeenWorker::Same);
    assert_eq!(state.observe_worker(original), SeenWorker::Same);
    state.mark_detached();
    assert!(state.follow(&run("daemon", 1)));
    assert_eq!(state.observe_worker(other), SeenWorker::Invalid);
    assert_eq!(*state.execution_instance.lock().unwrap(), Some(original));

    for (next, worker, seen) in [
        (run("daemon", 2), original, SeenWorker::Same),
        (run("another", 3), original, SeenWorker::Same),
        (run("a third", 4), other, SeenWorker::Replaced),
    ] {
        assert!(state.follow(&next));
        assert!(unsaid());
        assert_eq!(state.observe_worker(worker), seen);
        assert!(!unsaid());
        assert_eq!(*state.execution_instance.lock().unwrap(), Some(worker));
    }
    assert_eq!(state.observe_worker(original), SeenWorker::Invalid);
}

fn run(incarnation: &str, turn: u64) -> DaemonRun {
    DaemonRun {
        proof: proof(incarnation),
        turn: Some(turn.to_string().parse().unwrap()),
    }
}

/// The view asks for a certain daemon until it knows what runs in the terminal,
/// and only then can it tell whether another daemon has the same one.
#[test]
fn a_terminal_is_followed_to_the_daemon_that_took_it_over() {
    let worker = uuid::Uuid::new_v4();
    let known = |first: &DaemonRun| {
        let state = HostedPublishedState::new(None, true, Arc::new(|_| {}));
        assert!(state.follow(first));
        assert_eq!(state.expected_host().as_ref(), Some(&first.proof));
        assert!(
            !state.follow(&run("another", 7)),
            "nothing tells them apart"
        );
        assert_eq!(state.observe_worker(worker), SeenWorker::Same);
        state.confirm_attachment(&first.proof);
        assert_eq!(state.expected_host(), None);
        state
    };
    let state = known(&run("daemon", 1));
    state.event_sequence.store(9, Ordering::Release);
    state.generation.store(12, Ordering::Release);
    // One that ended before it attached the terminal isn't the one it is with.
    assert!(state.follow(&run("ended early", 2)));
    assert_eq!(state.proof(), Some(proof("daemon")));
    assert!(state.follow(&run("next", 3)));
    assert_eq!(state.event_sequence.load(Ordering::Acquire), 0);
    state.confirm_attachment(&proof("next"));
    assert_eq!(state.proof(), Some(proof("next")));
    // The next daemon's pictures count on from the last this view has.
    assert_eq!(state.acknowledged_generation.load(Ordering::Acquire), 12);
    // A daemon can also keep the proof of the one it takes over from.
    state.event_sequence.store(9, Ordering::Release);
    assert!(state.follow(&run("next", 4)));
    assert_eq!(state.event_sequence.load(Ordering::Acquire), 0);

    let unnamed = DaemonRun::from(proof("next"));
    let mut rebooted = run("next", 3);
    rebooted.proof.boot_id = cagents::model::BootId::new("another boot");
    // Its first run could take a position in the other's events for its own.
    for other in [run("next", 1), run("next", 2), unnamed, rebooted] {
        assert!(!known(&run("daemon", 2)).follow(&other), "{other:?}");
    }
}

#[test]
fn stopping_an_attachment_interrupts_blocked_socket_io() {
    let stop = Arc::new(WorkerStop::default());
    let (mut client, _server) = UnixStream::pair().unwrap();
    let registration = stop.register_connection(&client).unwrap();
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    let (finished_tx, finished_rx) = crossbeam_channel::bounded(1);
    let worker = thread::spawn(move || {
        use std::io::Write;
        started_tx.send(()).unwrap();
        let result = client.write_all(&vec![0; 4 * 1024 * 1024]);
        finished_tx.send(result.is_err()).unwrap();
    });
    started_rx.recv().unwrap();
    stop.request();
    assert!(finished_rx.recv_timeout(Duration::from_secs(1)).unwrap());
    worker.join().unwrap();
    drop(registration);
    assert!(stop.connection.lock().unwrap().is_none());
    let (client, _server) = UnixStream::pair().unwrap();
    let _registration = stop.register_connection(&client).unwrap();
    assert!(client.take_error().unwrap().is_none());
    use std::io::Read;
    assert_eq!((&client).read(&mut [0]).unwrap(), 0);
}

fn published_state(visible: bool) -> (HostedPublishedState, Arc<AtomicUsize>) {
    let wake_count = Arc::new(AtomicUsize::new(0));
    let callback_count = Arc::clone(&wake_count);
    let published = HostedPublishedState::new(
        None,
        visible,
        Arc::new(move |_| {
            callback_count.fetch_add(1, Ordering::Relaxed);
        }),
    );
    (published, wake_count)
}

#[test]
fn hidden_agent_activity_coalesces_and_clears_without_presentation_credit() {
    use cagents::agent::{Activity, ActivityState, Provider};
    let (published, wakes) = published_state(false);
    let (events, received) = crossbeam_channel::bounded(4);
    let working = Some(Activity::new(Provider::Omp, ActivityState::Working));
    published.observe_agent_activity(&events, working).unwrap();
    published.observe_agent_activity(&events, working).unwrap();
    assert_eq!(
        received.try_recv().unwrap(),
        TerminalEvent::AgentActivityChanged(working)
    );
    assert!(received.try_recv().is_err());
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    published.begin_event_drain();
    published.observe_agent_activity(&events, None).unwrap();
    assert_eq!(
        received.try_recv().unwrap(),
        TerminalEvent::AgentActivityChanged(None)
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    assert_eq!(
        published.snapshot_cursor(),
        cagents::terminal_ipc::SUPPRESS_GRID_REPLAY
    );
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
    assert!(published.acknowledgement_rx.try_recv().is_err());
}

#[test]
fn failed_activity_delivery_retains_clear_for_state_reconciliation() {
    use cagents::agent::{Activity, ActivityState, Provider};
    let (published, _) = published_state(false);
    let (events, _) = crossbeam_channel::bounded(1);
    *published.agent_activity.lock().unwrap() =
        Some(Activity::new(Provider::Codex, ActivityState::Working));
    assert!(published.observe_agent_activity(&events, None).is_err());
    assert_eq!(*published.agent_activity.lock().unwrap(), None);
}

#[test]
fn recovery_metadata_does_not_erase_pushed_activity() {
    use cagents::agent::{Activity, ActivityState, Provider};
    let (published, _) = published_state(false);
    let (events, received) = crossbeam_channel::bounded(8);
    let working = Some(Activity::new(Provider::Claude, ActivityState::Working));
    accept_server_event(
        &events,
        &published,
        1,
        TerminalEvent::AgentActivityChanged(working),
    )
    .unwrap();
    accept_server_event(
        &events,
        &published,
        2,
        TerminalEvent::ResumeHintChanged(Some("new recovery evidence".into())),
    )
    .unwrap();
    assert_eq!(*published.agent_activity.lock().unwrap(), working);
    assert_eq!(received.try_iter().count(), 2, "no invented activity clear");
    accept_server_event(
        &events,
        &published,
        3,
        TerminalEvent::AgentActivityChanged(None),
    )
    .unwrap();
    assert_eq!(*published.agent_activity.lock().unwrap(), None);
}

#[test]
fn hidden_output_observation_ignores_history_and_stale_epochs_without_visual_credit() {
    let (published, wakes) = published_state(false);
    published.observe_activity(Some(cagents::model::TerminalOutputActivity {
        sequence: 8,
        last_output_at_unix_ms: 100,
    }));
    assert!(
        !published.take_observed_output(),
        "attach history is not new output"
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 0);
    published.observe_output(0);
    published.observe_output(0);
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    assert!(
        published.take_observed_output(),
        "the first hidden output must be delivered"
    );
    assert!(!published.take_observed_output());
    published
        .output_observation
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .epoch = 1;
    published.begin_event_drain();
    published.observe_output(0);
    assert!(
        !published.take_observed_output(),
        "an in-flight old scope notification is stale"
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    published.observe_output(1);
    assert!(
        published.take_observed_output(),
        "acknowledgement rearms an offscreen surface"
    );
    assert_eq!(wakes.load(Ordering::Relaxed), 2);
    assert_eq!(published.generation.load(Ordering::Acquire), 0);
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
    assert!(published.acknowledgement_rx.try_recv().is_err());
    assert_eq!(
        published.snapshot_cursor(),
        cagents::terminal_ipc::SUPPRESS_GRID_REPLAY
    );
}

#[test]
fn connection_loss_invalidates_activity_without_discarding_grid_or_high_water() {
    for visible in [false, true] {
        let (published, wakes) = published_state(visible);
        let fact = cagents::model::TerminalOutputActivity {
            sequence: 10,
            last_output_at_unix_ms: 1_000,
        };
        published.publish(RenderSnapshot {
            generation: 1,
            activity: Some(fact),
            ..RenderSnapshot::empty()
        });
        let grid = published.snapshot.load_full();
        published.acknowledge(1);
        let before = wakes.load(Ordering::Relaxed);
        published.invalidate_activity();
        assert_eq!(published.activity(), None);
        assert!(Arc::ptr_eq(&grid, &published.snapshot.load_full()));
        assert_eq!(wakes.load(Ordering::Relaxed), before + usize::from(visible));
        published.observe_activity(Some(cagents::model::TerminalOutputActivity {
            sequence: 9,
            ..fact
        }));
        assert_eq!(published.activity(), None);
        // A validated same-incarnation descriptor can restore evidence even
        // when no new visual generation needs to cross the wire.
        published.observe_activity(Some(fact));
        assert_eq!(published.activity(), Some(fact));
        published.observe_activity(None);
        published.observe_activity(Some(cagents::model::TerminalOutputActivity {
            sequence: 9,
            ..fact
        }));
        assert_eq!(published.activity(), None);
    }
}

/// The next daemon hosts the same terminal and counts from the start.
#[test]
fn what_the_next_turn_of_the_daemon_says_is_news() {
    use cagents::model::TerminalOutputActivity;

    let (published, _) = published_state(false);
    let (events, received) = crossbeam_channel::bounded(4);
    let output = |sequence| TerminalOutputActivity {
        sequence,
        last_output_at_unix_ms: 1_000,
    };
    assert!(published.follow(&run("daemon", 1)));
    accept_server_event(&events, &published, 7, TerminalEvent::Bell).unwrap();
    published.observe_activity(Some(output(40)));

    // Reaching the same daemon again starts nothing over.
    assert!(published.follow(&run("daemon", 1)));
    accept_server_event(&events, &published, 1, TerminalEvent::Bell).unwrap();
    published.observe_activity(Some(output(2)));
    assert_eq!(received.try_iter().count(), 1);
    assert_eq!(published.activity(), Some(output(40)));

    assert!(published.follow(&run("daemon", 2)));
    assert_eq!(published.turn(), Some(DaemonTurn::FIRST.next()));
    accept_server_event(&events, &published, 1, TerminalEvent::Bell).unwrap();
    published.observe_activity(Some(output(2)));
    assert_eq!(received.try_iter().count(), 1);
    assert_eq!(published.activity(), Some(output(2)));
}

#[test]
fn permanent_handshake_failure_waits_for_inbox_space_or_stop() {
    for cancel in [false, true] {
        let (events, inbox) = crossbeam_channel::bounded(1);
        events.send(TerminalEvent::Bell).unwrap();
        let (wakes, wake_rx) = crossbeam_channel::unbounded();
        let published = HostedPublishedState::new(
            Some(proof("old")),
            false,
            Arc::new(move |_| {
                let _ = wakes.send(());
            }),
        );
        let stop = Arc::new(WorkerStop::default());
        let worker_stop = Arc::clone(&stop);
        let (finished, finish_rx) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let end = reject_handshake(
                &events,
                &published,
                &worker_stop,
                ProtocolError::new(ProtocolErrorCode::ProofMismatch, "old daemon", false),
            );
            finished.send(end).unwrap();
        });
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        if cancel {
            stop.request();
        } else {
            assert!(matches!(inbox.recv().unwrap(), TerminalEvent::Bell));
            assert!(matches!(
                inbox.recv_timeout(Duration::from_secs(5)).unwrap(),
                TerminalEvent::Error {
                    operation: "connect to cagents daemon",
                    ..
                }
            ));
        }
        assert_eq!(
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ConnectionEnd::Stop
        );
        worker.join().unwrap();
    }
}

fn session() -> TerminalSession {
    TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe {
            unset_environment: Default::default(),
            program: "/bin/sh".to_owned(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/"),
            environment: BTreeMap::new(),
        },
        None,
    )
    .session
}

#[test]
fn terminal_identity_is_published_only_after_attachment_acknowledgement() {
    for spawn in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let session = session();
        let pinned = proof("confirmed");
        let handle = if spawn {
            HostedTerminalHandle::attach_or_spawn_at(
                socket,
                session.clone(),
                TerminalSpawnOptions::default(),
                Some(pinned.clone()),
                |_| {},
            )
        } else {
            HostedTerminalHandle::connect_at(socket, session.id, Some(pinned.clone()), |_| {})
        }
        .unwrap();
        assert_eq!(handle.proof(), None);
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let send = |stream: &mut UnixStream, request_id, response| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: pinned.clone(),
                    message: ServerMessage::Response { response },
                },
            )
            .unwrap();
        };
        send(
            &mut stream,
            connect.request_id,
            ServerResponse::Connected {
                proof: pinned.clone(),
                resumed: Vec::new(),
            },
        );
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(request.proof, Some(pinned.clone()));
        match &request.request {
            ClientRequest::Spawn {
                session: requested, ..
            } if spawn => {
                assert_eq!(requested.id, session.id);
            }
            ClientRequest::Attach { terminal_id, .. } if !spawn => {
                assert_eq!(*terminal_id, session.id);
            }
            other => panic!("unexpected attachment request: {other:?}"),
        }
        // Daemon authentication and sending a fenced request are not proof
        // that the daemon has accepted the exact terminal identity.
        assert_eq!(handle.proof(), None);
        assert!(handle.wait_until_attached(Duration::ZERO).is_err());
        let terminal = TerminalDescriptor {
            screen_lost_after_crash: false,
            session,
            generation: 0,
            event_sequence: 0,
            activity: None,
            agent_activity: None,
            upgrade_sources: Vec::new(),
            upgrade_relaunches: Vec::new(),
            lineage: None,
            title: None,
            oldest_event_sequence: 1,
            attached: true,
            transcript: None,
        };
        send(
            &mut stream,
            request.request_id,
            if spawn {
                ServerResponse::Spawned { terminal }
            } else {
                ServerResponse::Attached { terminal }
            },
        );
        handle.wait_until_attached(Duration::from_secs(2)).unwrap();
        assert_eq!(handle.proof(), Some(pinned));
        assert!(matches!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::ResumeHintChanged(_)
        ));
    }
}

#[test]
fn an_older_daemon_can_refuse_terminal_attention_without_failing_the_pane() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = session();
    let terminal_id = session.id;
    let pinned = proof("legacy-read");
    let handle =
        HostedTerminalHandle::connect_at(socket, terminal_id, Some(pinned.clone()), |_| {})
            .unwrap();
    let mut stream = accept_connection(&listener);
    let send = |stream: &mut UnixStream, request_id, message| {
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: pinned.clone(),
                message,
            },
        )
        .unwrap();
    };
    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    send(
        &mut stream,
        Some(connect.request_id),
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: pinned.clone(),
                resumed: Vec::new(),
            },
        },
    );
    let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(
        matches!(attach.request, ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id)
    );
    send(
        &mut stream,
        Some(attach.request_id),
        ServerMessage::Response {
            response: ServerResponse::Attached {
                terminal: TerminalDescriptor {
                    session,
                    generation: 0,
                    event_sequence: 0,
                    activity: None,
                    agent_activity: None,
                    upgrade_sources: Vec::new(),
                    upgrade_relaunches: Vec::new(),
                    lineage: None,
                    title: None,
                    oldest_event_sequence: 1,
                    attached: true,
                    transcript: None,
                    screen_lost_after_crash: false,
                },
            },
        },
    );
    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::ResumeHintChanged(_)
    ));
    handle.acknowledge_conversation_attention().unwrap();
    let read = loop {
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        match request.request {
            ClientRequest::ChatAcknowledge { chat_id, .. } if chat_id == terminal_id => {
                break request;
            }
            ClientRequest::SetVisibility { .. } => send(
                &mut stream,
                Some(request.request_id),
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            ),
            unexpected => panic!("unexpected request before read: {unexpected:?}"),
        }
    };
    send(
        &mut stream,
        Some(read.request_id),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "Exact native chat is not hosted; explicit recovery is required",
            false,
        )),
    );
    send(
        &mut stream,
        None,
        ServerMessage::Event {
            terminal_id,
            sequence: 1,
            event: cagents::terminal_ipc::WireTerminalEvent::TitleChanged {
                title: "still attached".into(),
            },
        },
    );
    assert_eq!(
        handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::TitleChanged("still attached".into())
    );
    assert_eq!(handle.current_attachment().unwrap(), Some(pinned));
    handle.input(b"x".to_vec()).unwrap();
    let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(
        matches!(input.request, ClientRequest::Input { terminal_id: id, bytes } if id == terminal_id && bytes == b"x")
    );
}

#[test]
fn terminal_handshake_survives_timeout_mid_frame() {
    use std::io::Write;

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = session();
    let pinned = proof("split-handshake");
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        socket,
        session.clone(),
        TerminalSpawnOptions::default(),
        Some(pinned.clone()),
        |_| {},
    )
    .unwrap();
    let mut stream = accept_connection(&listener);
    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let mut frame = Vec::new();
    write_frame(
        &mut frame,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(connect.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();
    stream.write_all(&frame[..2]).unwrap();
    thread::sleep(HANDSHAKE_POLL_INTERVAL + Duration::from_millis(50));
    stream.write_all(&frame[2..]).unwrap();
    let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let terminal = TerminalDescriptor {
        screen_lost_after_crash: false,
        session,
        generation: 0,
        event_sequence: 0,
        activity: None,
        agent_activity: None,
        upgrade_sources: Vec::new(),
        upgrade_relaunches: Vec::new(),
        lineage: None,
        title: None,
        oldest_event_sequence: 1,
        attached: true,
        transcript: None,
    };
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(spawn.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Spawned { terminal },
            },
        },
    )
    .unwrap();
    handle.wait_until_attached(Duration::from_secs(2)).unwrap();
    assert_eq!(handle.proof(), Some(pinned));
}

#[test]
fn rejected_spawn_wakes_attachment_waiter_without_consuming_failure_event() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("rejected");
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        socket,
        session(),
        TerminalSpawnOptions::default(),
        Some(pinned.clone()),
        |_| {},
    )
    .unwrap();
    let mut stream = accept_connection(&listener);
    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(connect.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        },
    )
    .unwrap();
    let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(spawn.request, ClientRequest::Spawn { .. }));
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(spawn.request_id),
            proof: pinned,
            message: ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::PermissionDenied,
                "terminal access denied",
                false,
            )),
        },
    )
    .unwrap();
    let failure = handle
        .wait_until_attached(Duration::from_secs(2))
        .unwrap_err();
    assert!(failure.contains("terminal access denied"));
    assert_eq!(handle.proof(), None);
    assert!(matches!(
        handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Error {
            operation: "spawn hosted terminal",
            ..
        }
    ));
}

/// A start the daemon keeps refusing ends with its reason. Blaming the
/// connection would send the person to look in the wrong place.
#[test]
fn a_start_refused_until_time_runs_out_reports_the_daemons_reason() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("refusing");
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        socket,
        session(),
        TerminalSpawnOptions::default(),
        Some(pinned.clone()),
        |_| {},
    )
    .unwrap();
    let ended = Arc::new(AtomicBool::new(false));
    let daemon = thread::spawn({
        let ended = ended.clone();
        move || {
            let mut refusals = 0;
            listener.set_nonblocking(true).unwrap();
            while !ended.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = cagents::descriptor::accept(&listener) else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let answer = |stream: &mut UnixStream, request_id, message| {
                    write_frame(
                        stream,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request_id),
                            proof: pinned.clone(),
                            message,
                        },
                    )
                    .unwrap();
                };
                let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                answer(
                    &mut stream,
                    connect.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: pinned.clone(),
                            resumed: Vec::new(),
                        },
                    },
                );
                let spawn: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
                assert!(matches!(spawn.request, ClientRequest::Spawn { .. }));
                answer(
                    &mut stream,
                    spawn.request_id,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "the folder is gone",
                        true,
                    )),
                );
                refusals += 1;
                // Closing first could cost the handle the refusal.
                while let Ok(Some(_)) = read_frame::<ClientEnvelope>(&mut stream) {}
            }
            refusals
        }
    });
    let failure = handle.wait_until_attached(ATTACHMENT_TIMEOUT * 3);
    ended.store(true, Ordering::Release);
    assert_eq!(failure, Err("the folder is gone".to_owned()));
    assert!(daemon.join().unwrap() > 1, "it was tried again first");
}

fn assert_handshake_stops(message: ServerMessage, correlated: bool) {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("old");
    let (wake_tx, wake_rx) = crossbeam_channel::unbounded();
    let handle = HostedTerminalHandle::attach_or_spawn_at(
        socket,
        session(),
        TerminalSpawnOptions::default(),
        Some(pinned.clone()),
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    handle.input(b"must not replay".to_vec()).unwrap();
    let mut stream = accept_connection(&listener);
    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        connect.request,
        ClientRequest::Connect { expected_host: Some(expected), .. } if expected == pinned
    ));
    let expected_error = match &message {
        ServerMessage::Error(error) => Some(error.message.clone()),
        _ => None,
    };
    write_frame(
        &mut stream,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: correlated.then_some(connect.request_id),
            proof: proof("new"),
            message,
        },
    )
    .unwrap();

    let events = handle.events();
    assert!(matches!(
        events.recv_timeout(Duration::from_secs(2)).unwrap(),
        TerminalEvent::Error {
            operation: "connect to cagents daemon",
            message,
        } if expected_error.is_none_or(|expected| expected == message)
    ));
    wake_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // A second receive proves the worker exited, rather than backing off.
    assert_eq!(
        events.recv_timeout(Duration::from_secs(2)),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected)
    );
    assert_eq!(handle.input(vec![b'x']), Err(TerminalSendError::Closed));
    assert_eq!(handle.proof(), None);
    assert!(handle.wait_until_attached(Duration::ZERO).is_err());
    // Not even the queued input or original spawn intent crossed the fence.
    assert_eq!(read_frame::<ClientEnvelope>(&mut stream).unwrap(), None);
    assert!(matches!(
        cagents::descriptor::accept(&listener),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
}

#[test]
fn stale_handshake_stops_even_when_an_older_daemon_marks_it_retryable() {
    assert_handshake_stops(
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::ProofMismatch,
            "the request targets a different cagents daemon incarnation",
            true,
        )),
        true,
    );
}

#[test]
fn unsolicited_capacity_refusal_reports_the_daemons_reason() {
    assert_handshake_stops(
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::QueueFull,
            "the daemon is at client capacity",
            false,
        )),
        false,
    );
}

#[test]
fn non_retryable_handshake_failure_stops_the_client() {
    assert_handshake_stops(
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "terminal access denied",
            false,
        )),
        true,
    );
}

#[test]
fn connected_response_cannot_repin_a_stale_terminal() {
    assert_handshake_stops(
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof("new"),
                resumed: Vec::new(),
            },
        },
        true,
    );
}

#[test]
fn committed_shutdown_waits_for_replacement_before_requesting_recovery() {
    for during_attach in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let pinned = proof("old");
        let session = session();
        let handle =
            HostedTerminalHandle::connect_at(socket, session.id, Some(pinned.clone()), |_| {})
                .unwrap();
        let send = |stream: &mut UnixStream, request_id, proof, message| {
            write_frame(
                stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof,
                    message,
                },
            )
            .unwrap();
        };
        let shutdown = || ServerMessage::Error(ProtocolError::daemon_shutdown_committed());
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        send(
            &mut stream,
            connect.request_id,
            pinned.clone(),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        );
        let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(attach.request, ClientRequest::Attach { .. }));
        let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            visibility.request,
            ClientRequest::SetVisibility { .. }
        ));
        if !during_attach {
            send(
                &mut stream,
                attach.request_id,
                pinned.clone(),
                ServerMessage::Response {
                    response: ServerResponse::Attached {
                        terminal: TerminalDescriptor {
                            screen_lost_after_crash: false,
                            session,
                            generation: 0,
                            event_sequence: 0,
                            oldest_event_sequence: 1,
                            attached: true,
                            transcript: None,
                            activity: None,
                            agent_activity: None,
                            upgrade_sources: Vec::new(),
                            upgrade_relaunches: Vec::new(),
                            lineage: None,
                            title: None,
                        },
                    },
                },
            );
            handle.wait_until_attached(Duration::from_secs(2)).unwrap();
        }
        send(
            &mut stream,
            if during_attach {
                attach.request_id
            } else {
                visibility.request_id
            },
            pinned.clone(),
            shutdown(),
        );

        // The old daemon may still own the socket while it drains. Its
        // handshake refusal must not destroy the UI runtime either.
        let mut draining = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut draining).unwrap().unwrap();
        assert!(matches!(connect.request,
            ClientRequest::Connect { expected_host: Some(ref expected), .. } if expected == &pinned));
        send(
            &mut draining,
            connect.request_id,
            pinned.clone(),
            shutdown(),
        );

        let mut replacement = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut replacement).unwrap().unwrap();
        assert!(matches!(connect.request,
            ClientRequest::Connect { expected_host: Some(ref expected), .. } if expected == &pinned));
        assert!(
            handle
                .events()
                .try_iter()
                .all(|event| !matches!(event, TerminalEvent::Error { .. }))
        );
        // Queued input must never cross into a new incarnation. Recovery
        // must instead go through the UI's authenticated lineage checks.
        handle.input(b"must not replay".to_vec()).unwrap();
        send(
            &mut replacement,
            connect.request_id,
            proof("replacement"),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::ProofMismatch,
                "daemon was replaced",
                false,
            )),
        );
        assert!(matches!(
            handle
                .events()
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            TerminalEvent::Error {
                operation: "connect to cagents daemon",
                ..
            }
        ));
        assert_eq!(
            handle.events().recv_timeout(Duration::from_secs(2)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        );
        assert_eq!(
            read_frame::<ClientEnvelope>(&mut replacement).unwrap(),
            None
        );
    }
}

#[test]
fn recovered_terminal_does_not_send_input_without_the_exact_worker() {
    use cagents::terminal::ipc::capabilities::read_hello;

    for daemon_has_capability in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let listener = cagents::descriptor::bind(&socket).unwrap();
        let pinned = proof("recovery-daemon");
        let session = session();
        let worker = uuid::Uuid::new_v4();
        let handle = HostedTerminalHandle::connect_recovered_at(
            socket,
            session.id,
            pinned.clone(),
            worker,
            |_| {},
        )
        .unwrap();
        handle
            .input(b"keep this scoped to the worker".to_vec())
            .unwrap();
        let mut stream = accept_connection(&listener);
        let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        let capability = AttachCheckedTerminal::CAPABILITY;
        assert_eq!(
            hello.capabilities.unwrap(),
            Some(
                Capabilities::only(capability)
                    .with(Capability::DaemonLeaving)
                    .with(Capability::TerminalTyping)
            )
        );
        assert!(matches!(hello.envelope.request, ClientRequest::Connect {
            expected_host: Some(ref expected), ref resume,
        } if expected == &pinned && resume.is_empty()));
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        };
        if daemon_has_capability {
            write_frame(
                &mut stream,
                &Capabilities::only(capability).with_frame(welcome),
            )
            .unwrap();
            let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(&mut stream, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("only checked attachment precedes input")
            };
            let selection: AttachCheckedTerminal = request.decode_payload().unwrap();
            assert_eq!(selection.terminal_id, session.id);
            assert_eq!(selection.worker, worker);
            let mut terminal = TerminalDescriptor::relaunchable(session.id, session.launch, None);
            terminal.attached = true;
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                pinned,
                capability,
                AttachCheckedTerminalReply {
                    terminal,
                    worker: uuid::Uuid::new_v4(),
                },
            )
            .unwrap();
            write_frame(&mut stream, &reply.wire()).unwrap();
        } else {
            write_frame(&mut stream, &welcome).unwrap();
        }
        let error = handle
            .wait_until_attached(Duration::from_secs(2))
            .unwrap_err();
        assert!(
            error.contains(if daemon_has_capability {
                "worker changed"
            } else {
                "Update cagents"
            }),
            "{error}"
        );
        assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
    }
}

#[test]
fn checked_attachment_retries_transport_refusals_with_its_original_worker_and_cursor() {
    use cagents::terminal::ipc::capabilities::read_hello;

    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("recovery-daemon");
    let session = session();
    let worker = uuid::Uuid::new_v4();
    let handle = HostedTerminalHandle::connect_recovered_at(
        socket,
        session.id,
        pinned.clone(),
        worker,
        |_| {},
    )
    .unwrap();
    let capability = AttachCheckedTerminal::CAPABILITY;
    let mut first_cursors = None;
    for failure in [
        Some(ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::QueueFull,
            "terminal replay queue is full",
            true,
        ))),
        Some(ServerMessage::HostShuttingDown),
        None,
    ] {
        let mut stream = accept_connection(&listener);
        let hello = read_hello::<ClientEnvelope>(&mut stream, MAX_FRAME_BYTES)
            .unwrap()
            .unwrap();
        assert!(matches!(hello.envelope.request, ClientRequest::Connect {
            expected_host: Some(ref expected), ref resume,
        } if expected == &pinned && resume.is_empty()));
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.envelope.request_id),
            proof: pinned.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            },
        };
        write_frame(
            &mut stream,
            &Capabilities::only(capability).with_frame(welcome),
        )
        .unwrap();
        let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
            .read_decoding(&mut stream, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap()
        else {
            panic!("the reconnect must check the recovered worker");
        };
        let selection: AttachCheckedTerminal = request.decode_payload().unwrap();
        assert_eq!(selection.terminal_id, session.id);
        assert_eq!(selection.worker, worker);
        let cursors = (selection.after_generation, selection.after_event_sequence);
        assert_eq!(*first_cursors.get_or_insert(cursors), cursors);

        if let Some(message) = failure {
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: pinned.clone(),
                    message,
                },
            )
            .unwrap();
            assert!(read_frame::<ClientEnvelope>(&mut stream).unwrap().is_none());
        } else {
            let mut terminal =
                TerminalDescriptor::relaunchable(session.id, session.launch.clone(), None);
            terminal.attached = true;
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                pinned.clone(),
                capability,
                AttachCheckedTerminalReply { terminal, worker },
            )
            .unwrap();
            write_frame(&mut stream, &reply.wire()).unwrap();
            handle.wait_until_attached(Duration::from_secs(2)).unwrap();
            assert!(
                handle
                    .events()
                    .try_iter()
                    .all(|event| { !matches!(event, TerminalEvent::Error { .. }) })
            );
        }
    }
}

#[test]
fn transient_disconnect_and_retryable_handshake_preserve_same_host_reconnect() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let pinned = proof("same");
    let terminal_id = TerminalId::new();
    let handle =
        HostedTerminalHandle::connect_at(socket, terminal_id, Some(pinned.clone()), |_| {})
            .unwrap();
    handle.input(vec![b'x']).unwrap();

    for attempt in 0..3 {
        let mut stream = accept_connection(&listener);
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            connect.request,
            ClientRequest::Connect { expected_host: Some(expected), .. } if expected == pinned
        ));
        if attempt == 0 {
            // EOF before the handshake remains a transient transport error.
            continue;
        }
        let message = if attempt == 1 {
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::QueueFull,
                "daemon is busy",
                true,
            ))
        } else {
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: pinned.clone(),
                    resumed: Vec::new(),
                },
            }
        };
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: pinned.clone(),
                message,
            },
        )
        .unwrap();
        if attempt == 1 {
            continue;
        }
        let attach: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(attach.proof, Some(pinned.clone()));
        assert!(matches!(
            attach.request,
            ClientRequest::Attach { terminal_id: id, .. } if id == terminal_id
        ));
        let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            visibility.request,
            ClientRequest::SetVisibility { .. }
        ));
        assert_eq!(handle.proof(), None);
        let mut terminal = TerminalDescriptor::relaunchable(
            terminal_id,
            LaunchRecipe::shell("/".into()).unwrap(),
            None,
        );
        terminal.attached = true;
        write_frame(
            &mut stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(attach.request_id),
                proof: pinned.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Attached { terminal },
                },
            },
        )
        .unwrap();
        let input: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(input.proof, Some(pinned.clone()));
        assert!(matches!(
            input.request,
            ClientRequest::Input { terminal_id: id, bytes }
                if id == terminal_id && bytes == *b"x"
        ));
        // Being turned away for a moment is nobody's concern.
        assert!(
            handle
                .events()
                .try_iter()
                .all(|event| !matches!(event, TerminalEvent::Error { .. }))
        );
        drop(handle);
        break;
    }
}

#[test]
fn hidden_semantic_events_wake_and_are_drainable_without_visual_wakes() {
    let (published, wake_count) = published_state(false);
    let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

    published.publish(RenderSnapshot::detached(7));
    assert_eq!(wake_count.load(Ordering::Relaxed), 0);
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);

    let exited = TerminalEvent::Exited {
        exit_code: 1,
        signal: None,
        intentional: false,
    };
    let error = TerminalEvent::Error {
        operation: "read hosted terminal",
        message: "connection closed".to_owned(),
    };
    accept_server_event(&event_tx, &published, 1, exited.clone()).unwrap();
    accept_server_event(&event_tx, &published, 2, error.clone()).unwrap();

    assert_eq!(wake_count.load(Ordering::Relaxed), 1);
    published.begin_event_drain();
    assert_eq!(event_rx.try_iter().collect::<Vec<_>>(), vec![exited, error]);
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
}

#[test]
fn semantic_wakes_coalesce_at_queue_capacity_and_rearm_after_drain() {
    let (published, wake_count) = published_state(false);
    let (event_tx, event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

    for sequence in 1..=EVENT_CAPACITY as u64 {
        accept_server_event(&event_tx, &published, sequence, TerminalEvent::Bell).unwrap();
    }
    assert_eq!(wake_count.load(Ordering::Relaxed), 1);
    assert!(matches!(
        accept_server_event(
            &event_tx,
            &published,
            EVENT_CAPACITY as u64 + 1,
            TerminalEvent::Bell
        ),
        Err(TrySendError::Full(TerminalEvent::Bell))
    ));
    assert_eq!(wake_count.load(Ordering::Relaxed), 1);

    published.begin_event_drain();
    assert_eq!(event_rx.try_iter().count(), EVENT_CAPACITY);
    accept_server_event(
        &event_tx,
        &published,
        EVENT_CAPACITY as u64 + 1,
        TerminalEvent::Bell,
    )
    .unwrap();

    assert_eq!(wake_count.load(Ordering::Relaxed), 2);
    assert_eq!(event_rx.try_recv(), Ok(TerminalEvent::Bell));
}

/// A published state whose wake callback records the generation of every
/// wake it emits, so a test can assert what the UI was actually told
/// rather than only how often it was woken.
fn recording_published_state(
    visible: bool,
) -> (HostedPublishedState, impl Fn() -> Vec<u64> + Clone) {
    let announced = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&announced);
    let published = HostedPublishedState::new(
        None,
        visible,
        Arc::new(move |wake: TerminalWake| {
            recorder
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(wake.generation);
        }),
    );
    (published, move || {
        announced
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    })
}

fn published_grid(generation: u64, text: &str) -> RenderSnapshot {
    use cagents::terminal::{CellSnapshot, CellText, RowSnapshot};
    RenderSnapshot {
        generation,
        columns: 1,
        rows: 1,
        lines: vec![Arc::new(RowSnapshot {
            wrapped: false,
            hyperlinks: Vec::new(),
            cells: vec![CellSnapshot {
                text: CellText::new(text),
                ..CellSnapshot::default()
            }],
        })]
        .into(),
        ..RenderSnapshot::empty()
    }
}

#[test]
fn visual_and_semantic_wake_edges_are_independent() {
    let (published, wake_count) = published_state(true);
    let (event_tx, _event_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

    published.publish(RenderSnapshot::detached(1));
    accept_server_event(&event_tx, &published, 1, TerminalEvent::Bell).unwrap();

    assert_eq!(wake_count.load(Ordering::Relaxed), 2);
    assert_eq!(published.announced_generation.load(Ordering::Acquire), 1);
    assert!(published.semantic_wake_pending.load(Ordering::Acquire));
    published.begin_event_drain();
    assert_eq!(published.announced_generation.load(Ordering::Acquire), 1);
    assert!(!published.semantic_wake_pending.load(Ordering::Acquire));
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
}

/// The defect this protects against: a wake the UI was handed but never
/// answered with a draw - the card was not mounted in the view that wake
/// produced - used to suppress every later generation, so the terminal
/// stayed frozen until an unrelated pointer event repainted the widget
/// from this snapshot.
#[test]
fn a_generation_no_draw_answered_does_not_silence_the_next_one() {
    let (published, announced) = recording_published_state(true);

    published.publish(published_grid(1, "a"));
    assert_eq!(announced(), vec![1]);

    published.publish(published_grid(2, "b"));

    assert_eq!(announced(), vec![1, 2]);
    assert_eq!(published.snapshot.load().lines[0].cells[0].text, "b");
    // The draw that second wake produces is what returns the redraw credit
    // the daemon withholds its next capture for.
    published.acknowledge(2);
    assert_eq!(published.acknowledgement_rx.try_recv(), Ok(()));
}

/// A terminal at full output rate must still cost one wake per drawn
/// frame, which is the reason the announcement is a watermark rather than
/// an unconditional edge: a capture that also carries a new activity fact
/// is still one repaint.
#[test]
fn a_published_generation_is_announced_once_even_when_its_activity_changed() {
    let (published, announced) = recording_published_state(true);

    published.publish(RenderSnapshot {
        activity: Some(cagents::model::TerminalOutputActivity {
            sequence: 7,
            last_output_at_unix_ms: 1,
        }),
        ..published_grid(1, "a")
    });

    assert_eq!(announced(), vec![1]);
    assert_eq!(published.activity().map(|fact| fact.sequence), Some(7));
}

/// Reveal owes the UI a repaint that no generation can carry: the grid it
/// holds is a detached marker, or one the UI drew before it was hidden.
/// The announcement for that generation has already been spent.
#[test]
fn a_reveal_announces_a_repaint_after_an_unanswered_generation() {
    let (published, announced) = recording_published_state(true);

    published.publish(published_grid(1, "a"));
    published.set_visible(false);
    published.set_visible(true);

    assert_eq!(announced(), vec![1, 1]);
}

fn frame_text(published: &HostedPublishedState) -> Option<String> {
    let frame = published.frame();
    (!frame.detached).then(|| frame.lines[0].cells[0].text.as_str().to_owned())
}

/// Hibernating gives up the grid as far as the protocol is concerned, and
/// only that far: the pane goes on showing it until a live one arrives.
#[test]
fn a_hibernated_view_draws_its_last_grid_until_a_live_one_replaces_it() {
    let (published, _wake_count) = published_state(true);
    published.publish(published_grid(3, "a"));

    published.hibernate();
    assert!(published.snapshot.load().detached);
    assert_eq!(frame_text(&published).as_deref(), Some("a"));

    // Coming back still asks the daemon for a whole grid, because the
    // kept one is a picture and no longer a base for deltas.
    published.set_visible(true);
    assert_eq!(published.snapshot_cursor(), 0);
    assert_eq!(frame_text(&published).as_deref(), Some("a"));

    // Hibernated again before that grid arrived, it keeps the picture.
    published.hibernate();
    assert_eq!(frame_text(&published).as_deref(), Some("a"));

    // The same generation repopulates the view, and nothing stale is
    // held once it has.
    published.set_visible(true);
    published.publish(published_grid(3, "b"));
    assert_eq!(frame_text(&published).as_deref(), Some("b"));
    assert!(published.retained.load().is_none());
}

#[test]
fn hibernated_grid_expires_releases_memory_and_reveals_from_a_full_snapshot() {
    let (published, _) = published_state(true);
    published.publish(published_grid(3, "before"));
    let old = Arc::downgrade(&published.snapshot.load_full());
    let now = Instant::now();
    published.hibernate_at(now);
    assert!(old.upgrade().is_some());
    assert_eq!(frame_text(&published).as_deref(), Some("before"));
    published.expire_retained(now + RETAINED_FRAME_TTL - Duration::from_nanos(1));
    assert!(old.upgrade().is_some());
    published.expire_retained(now + RETAINED_FRAME_TTL);
    assert!(
        old.upgrade().is_none(),
        "the cold terminal still owns its old grid"
    );
    assert!(published.retained.load().is_none());
    published.set_visible(true);
    assert_eq!(published.snapshot_cursor(), 0);
    assert!(published.frame().detached);
    published.publish(published_grid(3, "after"));
    assert_eq!(frame_text(&published).as_deref(), Some("after"));
}

#[test]
fn idle_and_saturated_workers_wake_to_release_an_expired_grid() {
    for saturated in [false, true] {
        let (published, _) = published_state(true);
        published.publish(published_grid(3, "before"));
        let old = Arc::downgrade(&published.snapshot.load_full());
        let stop = WorkerStop::default();
        let (_command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
        let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
        published.hibernate_at(Instant::now() - RETAINED_FRAME_TTL);
        // Publication wakes a worker that might already be waiting before
        // the UI's Hibernate call finishes. It does not grant redraw credit.
        assert_eq!(published.acknowledgement_rx.try_recv(), Ok(()));
        assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 0);
        let work = if saturated {
            wait_for_server_or_stop(&stop, &server_rx, &published)
        } else {
            wait_for_client_work(&stop, &command_rx, &server_rx, &published)
        };
        assert!(matches!(work, ClientWork::RetainedExpired));
        published.expire_retained(Instant::now());
        assert!(old.upgrade().is_none());
        assert!(published.retained.load().is_none());
    }
}

#[test]
fn a_view_with_nothing_to_show_keeps_nothing_when_hibernated() {
    // Never painted: there is no last grid.
    let (published, _wake_count) = published_state(true);
    published.hibernate();
    assert!(published.retained.load().is_none());
    assert_eq!(frame_text(&published), None);

    // A terminal that could not be attached has no next frame for an old
    // picture to stand in for.
    let (published, _wake_count) = published_state(true);
    published.publish(published_grid(1, "a"));
    published.hibernate();
    published.mark_detached();
    assert_eq!(frame_text(&published), None);
}

#[test]
fn reconnect_visibility_vote_tracks_current_handle_state() {
    let (published, _wake_count) = published_state(false);

    assert_eq!(published.desired_visibility(), TerminalVisibility::Hidden);
    published.set_visible(true);
    assert_eq!(published.desired_visibility(), TerminalVisibility::Visible);
    published.set_visible(false);
    assert_eq!(published.desired_visibility(), TerminalVisibility::Hidden);
    published.hibernate();
    assert_eq!(
        published.desired_visibility(),
        TerminalVisibility::Hibernated
    );
}

/// Hiding a view that is already hidden sends nothing, so it succeeds even
/// with the queue full. A refused hide leaves the view visible, to be hidden
/// by the next attempt, and a hibernated view still says it is only hidden.
#[test]
fn a_hidden_view_is_not_hidden_again() {
    // No command fits in this handle's queue.
    let (handle, _receiver) = HostedTerminalHandle::blocked_commands_for_test(TerminalId::new());
    assert_eq!(handle.hide(), Err(TerminalSendError::Full));
    assert_eq!(handle.visibility(), TerminalVisibility::Visible);
    assert_eq!(handle.hide(), Err(TerminalSendError::Full));

    handle.inner.published.set_visible(false);
    assert_eq!(handle.hide(), Ok(()));
    assert_eq!(handle.visibility(), TerminalVisibility::Hidden);

    handle.inner.published.hibernate();
    assert_eq!(handle.hide(), Err(TerminalSendError::Full));

    // A view whose connection has ended still says so.
    handle.inner.published.set_visible(false);
    handle.stop_for_test();
    assert_eq!(handle.hide(), Err(TerminalSendError::Closed));
}

#[test]
fn requested_stop_preempts_a_waiting_shutdown_before_reconnect() {
    let stop = WorkerStop::default();
    let (command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
    let (completed_tx, _completed_rx) = crossbeam_channel::bounded(1);
    command_tx
        .try_send(ClientCommand::ShutdownTerminal(completed_tx))
        .unwrap();
    let mut outbox = Outbox::new(command_rx);

    stop.request();

    assert_eq!(
        wait_before_reconnect(&stop, &mut outbox, MAX_RECONNECT_DELAY),
        ConnectionEnd::Stop
    );
}

#[test]
fn queued_input_wakes_client_without_waiting_for_server_io() {
    let stop = WorkerStop::default();
    let (command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
    let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
    let (published, _) = published_state(true);
    command_tx
        .try_send(ClientCommand::Input(vec![b'x']))
        .unwrap();

    assert!(matches!(
        wait_for_client_work(&stop, &command_rx, &server_rx, &published),
        ClientWork::Command(ClientCommand::Input(bytes)) if bytes == *b"x"
    ));
}

#[test]
fn redraw_credit_wakes_idle_client_and_coalesces_to_latest_generation() {
    let stop = WorkerStop::default();
    let (_command_tx, command_rx) = crossbeam_channel::bounded(COMMAND_CAPACITY);
    let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);
    let (published, _) = published_state(true);

    published.acknowledge(1);
    published.acknowledge(2);
    published.acknowledge(1);
    assert!(matches!(
        wait_for_client_work(&stop, &command_rx, &server_rx, &published),
        ClientWork::Acknowledge
    ));
    assert_eq!(published.acknowledged_generation.load(Ordering::Acquire), 2);
    assert_eq!(
        published.acknowledgement_rx.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    );
    published.acknowledge(2);
    assert_eq!(
        published.acknowledgement_rx.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    );
    published.acknowledge(3);
    assert!(matches!(
        wait_for_client_work(&stop, &command_rx, &server_rx, &published),
        ClientWork::Acknowledge
    ));
}

#[test]
fn progressive_snapshots_return_redraw_credit_without_mouse_or_keyboard_input() {
    use cagents::terminal::{CellSnapshot, CellText, RowSnapshot};

    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = cagents::descriptor::bind(&socket).unwrap();
    let session = session();
    let terminal_id = session.id;
    let pinned = proof("progressive");
    let (wake_tx, wake_rx) = crossbeam_channel::unbounded();
    let handle =
        HostedTerminalHandle::connect_at(socket, terminal_id, Some(pinned.clone()), move |wake| {
            let _ = wake_tx.send(wake);
        })
        .unwrap();
    let mut stream = accept_connection(&listener);
    let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    let send = |stream: &mut UnixStream, request_id, message| {
        write_frame(
            stream,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: pinned.clone(),
                message,
            },
        )
        .unwrap();
    };
    send(
        &mut stream,
        Some(connect.request_id),
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: pinned.clone(),
                resumed: vec![TerminalDescriptor {
                    screen_lost_after_crash: false,
                    session,
                    generation: 0,
                    event_sequence: 0,
                    activity: None,
                    agent_activity: None,
                    upgrade_sources: Vec::new(),
                    upgrade_relaunches: Vec::new(),
                    lineage: None,
                    title: None,
                    oldest_event_sequence: 1,
                    attached: true,
                    transcript: None,
                }],
            },
        },
    );
    let visibility: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        visibility.request,
        ClientRequest::SetVisibility { .. }
    ));
    send(
        &mut stream,
        Some(visibility.request_id),
        ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
    );

    let mut previous = RenderSnapshot::empty();
    for (index, text) in ["a", "b", "c"].into_iter().enumerate() {
        let generation = index as u64 + 1;
        send(
            &mut stream,
            None,
            ServerMessage::Redraw {
                terminal_id,
                generation,
            },
        );
        let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::Snapshot { terminal_id: id, after_generation }
                if id == terminal_id && after_generation == generation - 1
        ));
        let snapshot = RenderSnapshot {
            generation,
            columns: 1,
            rows: 1,
            lines: vec![Arc::new(RowSnapshot {
                wrapped: false,
                hyperlinks: Vec::new(),
                cells: vec![CellSnapshot {
                    text: CellText::new(text),
                    ..CellSnapshot::default()
                }],
            })]
            .into(),
            ..RenderSnapshot::empty()
        };
        send(
            &mut stream,
            Some(request.request_id),
            ServerMessage::Response {
                response: ServerResponse::Snapshot {
                    terminal_id,
                    snapshot: Some(TerminalSnapshot::diff(&snapshot, &previous)),
                },
            },
        );
        // Confirming the resumed attachment also wakes the view once,
        // before any frame, so its owner sees the attachment is current.
        let wake = std::iter::repeat_with(|| wake_rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .find(|wake| wake.generation != 0)
            .unwrap();
        assert_eq!(wake.generation, generation);
        let observed = handle.snapshot();
        assert_eq!(observed.lines[0].cells[0].text, text);
        handle.acknowledge_redraw(observed.generation);
        let ack: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert!(matches!(
            ack.request,
            ClientRequest::AcknowledgeRedraw { terminal_id: id, generation: acknowledged }
                if id == terminal_id && acknowledged == generation
        ));
        send(
            &mut stream,
            Some(ack.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        previous = snapshot;
    }

    // Repaint traffic already in flight must not rebuild a hibernated
    // view, even when another subscriber keeps this terminal visible.
    handle.hibernate().unwrap();
    let hibernate: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(hibernate.request, ClientRequest::Hibernate { .. }));
    let mut background = previous.clone();
    background.generation += 1;
    send(
        &mut stream,
        None,
        ServerMessage::Snapshot {
            terminal_id,
            snapshot: TerminalSnapshot::full(&background),
        },
    );
    send(
        &mut stream,
        None,
        ServerMessage::Redraw {
            terminal_id,
            generation: background.generation,
        },
    );
    send(
        &mut stream,
        None,
        ServerMessage::Event {
            terminal_id,
            sequence: 1,
            event: cagents::terminal_ipc::WireTerminalEvent::Bell,
        },
    );
    assert_eq!(
        handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Bell
    );
    assert!(handle.snapshot().detached);
    assert_eq!(handle.generation(), previous.generation);
    // The pane keeps showing the grid it hibernated with.
    assert_eq!(handle.frame().lines[0].cells[0].text, "c");

    // Resume before the old hibernate ACK arrives. It must not override
    // the newer visibility, and the same retained generation must restore
    // successfully without requiring another byte of process output.
    handle.restore(true).unwrap();
    let resume: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        resume.request,
        ClientRequest::Resume { visible: true, .. }
    ));
    for request_id in [hibernate.request_id, resume.request_id] {
        send(
            &mut stream,
            Some(request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
    }
    send(
        &mut stream,
        None,
        ServerMessage::Redraw {
            terminal_id,
            generation: previous.generation,
        },
    );
    let repaint: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(
        repaint.request,
        ClientRequest::Snapshot {
            after_generation: 0,
            ..
        }
    ));
    send(
        &mut stream,
        Some(repaint.request_id),
        ServerMessage::Response {
            response: ServerResponse::Snapshot {
                terminal_id,
                snapshot: Some(TerminalSnapshot::full(&previous)),
            },
        },
    );
    send(
        &mut stream,
        None,
        ServerMessage::Event {
            terminal_id,
            sequence: 2,
            event: cagents::terminal_ipc::WireTerminalEvent::Bell,
        },
    );
    assert_eq!(
        handle
            .events()
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        TerminalEvent::Bell
    );
    let restored = handle.snapshot();
    assert!(!restored.detached);
    assert_eq!(restored.generation, previous.generation);
    assert_eq!(restored.lines[0].cells[0].text, "c");
    drop(handle);
}

#[test]
fn requested_stop_wakes_server_only_wait_at_request_saturation() {
    let (published, _) = published_state(true);
    let stop = WorkerStop::default();
    let (_server_tx, server_rx) = crossbeam_channel::bounded(EVENT_CAPACITY);

    stop.request();

    assert!(matches!(
        wait_for_server_or_stop(&stop, &server_rx, &published),
        ClientWork::Stop
    ));
}
