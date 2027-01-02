use super::*;
use crate::model::{BootId, HostIncarnation, HostSessionId};

fn host() -> SharedHost {
    Arc::new(HostLock::new(HostState::new(HostSessionProof {
        host_session_id: HostSessionId::new("capacity-test"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    })))
}

fn session() -> Session {
    Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: crate::model::LaunchRecipe {
                program: "/missing-provider-never-constructed".into(),
                arguments: Vec::new(),
                working_directory: "/missing-capacity-test-project".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}

#[test]
fn the_resident_census_names_transcripts_held_by_close_and_handoff() {
    use crate::host::client::tests::{terminal_with_transcript, with_resident_census_client};
    use std::path::PathBuf;

    let host = host();
    let mut source = session();
    let original_path = PathBuf::from("/transcripts/original.log");
    let current_path = PathBuf::from("/transcripts/current.log");
    let replacement_path = PathBuf::from("/transcripts/replacement.log");
    let recipe = source.launch.recipe.clone();
    let mut paired = terminal_with_transcript(recipe.clone(), original_path.clone());
    paired.id = source.id;
    source.terminal = Some(Box::new(paired));
    let mut current = source.clone();
    current.terminal.as_mut().unwrap().transcript_path = Some(current_path.clone());
    let close = Reservation::removing(&host, &mut host.lock().unwrap(), &source, current).unwrap();

    with_resident_census_client(&host, |client| {
        let resident = client.resident_terminals().unwrap();
        assert_eq!(resident.terminals, [source.id]);
        assert_eq!(resident.transcripts, [current_path, original_path.clone()]);

        drop(close);
        let resident = client.resident_terminals().unwrap();
        assert!(resident.terminals.is_empty());
        assert!(resident.transcripts.is_empty());

        let replacement = terminal_with_transcript(recipe, replacement_path.clone());
        host.lock().unwrap().chat_handoffs.insert(
            source.id,
            TerminalHandoff::new(
                source.clone(),
                replacement,
                0,
                Default::default(),
                Instant::now() + ACKNOWLEDGEMENT_GRACE,
            ),
        );
        let resident = client.resident_terminals().unwrap();
        assert_eq!(resident.terminals, [source.id]);
        assert_eq!(resident.transcripts, [original_path, replacement_path]);
    });
}

/// A chat on its way to a terminal has no process to read from. A reader who
/// asks for a window of its own is given the one its receipt keeps, and told
/// that no more comes from the process that kept the chat.
#[test]
fn a_chat_being_handed_off_has_only_the_window_its_receipt_keeps() {
    use crate::{
        chat::own_window::{Ask, Scope},
        host::{chat::own_window, client::tests::terminal_with_transcript},
    };
    const SHOWN: ClientId = 1;
    const HIDDEN: ClientId = 2;
    let host = host();
    let source = session();
    let chat = source.id;
    let replacement = terminal_with_transcript(
        source.launch.recipe.clone(),
        "/transcripts/replacement.log".into(),
    );
    host.lock().unwrap().chat_handoffs.insert(
        chat,
        TerminalHandoff::new(
            source,
            replacement,
            4,
            [(SHOWN, true), (HIDDEN, false)].into(),
            Instant::now() + ACKNOWLEDGEMENT_GRACE,
        ),
    );
    let ask = |after| Ask {
        chat,
        rows: 256,
        from: None,
        before: None,
        after,
        more: false,
        held: None,
    };
    let shown = |after| {
        let reply = own_window(&host, SHOWN, &ask(after)).unwrap();
        assert_eq!(reply.scope, Scope::Ended);
        match postcard::from_bytes(&reply.response).unwrap() {
            ServerResponse::ChatSnapshot { snapshot, .. } => snapshot,
            other => panic!("unexpected window: {other:?}"),
        }
    };
    assert_eq!(shown(None).unwrap().generation, 4);
    assert!(shown(Some(4)).is_none(), "it holds that window already");
    assert!(own_window(&host, HIDDEN, &ask(None)).is_err());
    assert!(own_window(&host, 3, &ask(None)).is_err());
}

#[test]
fn shared_chat_removal_allows_exact_cleanup_but_fences_identical_startup() {
    use crate::{
        host::{model::Registry, workspace},
        model::{CardId, CardKind},
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };
    // A close of a conversation whose provider named it after it
    // started, from a pane that records that name, is the same cleanup;
    // a pane naming another conversation is not.
    for purpose in [
        "startup",
        "transition",
        "close",
        "named close",
        "misnamed close",
    ] {
        let cleanup = matches!(purpose, "close" | "named close");
        let directory = crate::fixture_tempdir().unwrap();
        let host = host();
        host.lock()
            .unwrap()
            .install_model(Registry::at(&directory.path().join("workspace.sqlite")).unwrap());
        workspace::edit(
            &host,
            0,
            ModelEdit::OpenProject {
                repository: directory.path().into(),
                name: "Fixture".into(),
                kind: Default::default(),
            },
        )
        .unwrap();
        let mut source = session();
        source.proof = Some(host.lock().unwrap().proof().clone());
        source.launch.recipe.working_directory = directory.path().into();
        let mut named = source.clone();
        named.launch.session_id = Some("provider-named".into());
        let shown = match purpose {
            "named close" => named.clone(),
            "misnamed close" => {
                let mut other = source.clone();
                other.launch.session_id = Some("another-conversation".into());
                other
            }
            _ => source.clone(),
        };
        let scope = Scope::Worktree {
            repository: directory.path().into(),
            path: directory.path().into(),
        };
        let pane = Pane {
            id: CardId::new(),
            title: "Original chat".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Chat(shown),
        };
        let model = workspace::edit(
            &host,
            0,
            ModelEdit::SeedView {
                scope: scope.clone(),
                panes: vec![pane.clone()],
                closed: vec![],
            },
        )
        .unwrap();
        let operation = uuid::Uuid::new_v4();
        let removal = ModelEdit::ChangeView {
            scope,
            expected_revision: model.views[0].revision,
            operation,
            change: Change::RemoveSource {
                registry: model.identity,
                repository: directory.path().into(),
                before: pane.clone(),
                terminal: None,
                capture: None,
            },
        };
        let reservation = if purpose.ends_with("close") {
            let current = if purpose == "close" {
                source.clone()
            } else {
                named.clone()
            };
            Reservation::removing(&host, &mut host.lock().unwrap(), &source, current).unwrap()
        } else if purpose == "transition" {
            Reservation::closing(&host, &mut host.lock().unwrap(), &source).unwrap()
        } else {
            Reservation::new(&host, &source).unwrap().unwrap()
        };
        let result = workspace::edit(&host, 0, removal);
        assert_eq!(result.is_ok(), cleanup, "cleanup={cleanup}: {result:?}");
        let writer = workspace::writer(&host).unwrap();
        assert_eq!(
            writer
                .lock()
                .unwrap()
                .view_operation_seen(operation)
                .unwrap(),
            cleanup
        );
        let current = workspace::snapshot(&host, None).unwrap();
        assert_eq!(current.views[0].panes.contains(&pane), !cleanup);
        drop(reservation);
        assert!(host.lock().unwrap().chat_close_reservations.is_empty());
    }
}

#[test]
fn same_launch_can_retry_after_pending_admission_and_shutdown_end() {
    let host = host();
    let mut source = session();
    source.launch.session_id = Some("92bec561-2706-4e26-a34d-468f5a67148c".into());
    host.lock().unwrap().set_shutting_down(true);
    assert!(Reservation::new(&host, &source).err().unwrap().retryable);
    host.lock().unwrap().set_shutting_down(false);
    let held = Reservation::new(&host, &source).unwrap();
    assert!(Reservation::new(&host, &source).err().unwrap().retryable);
    let mut changed = source.clone();
    changed
        .launch
        .recipe
        .arguments
        .push("--another-source".into());
    assert!(!Reservation::new(&host, &changed).err().unwrap().retryable);
    let mut other_pane = source.clone();
    other_pane.id = TerminalId::new();
    assert!(
        Reservation::new(&host, &other_pane)
            .err()
            .unwrap()
            .retryable
    );
    drop(held);
    assert!(Reservation::new(&host, &source).unwrap().is_some());
}

#[test]
fn rejected_start_precedes_account_setup_and_provider_history_reads() {
    let host = host();
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        let occupied = session();
        state.chat_spawning.insert(occupied.id, occupied);
    }
    // This launch cannot pass account/history/adapter setup. Capacity must
    // be the first failure, before any attempt to create its environment.
    let mut rejected = session();
    rejected.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    let failure = start(&host, 1, rejected, None, false, None, Default::default()).unwrap_err();
    assert_eq!(failure.code, ProtocolErrorCode::ChatCapacity);
    assert!(failure.message.starts_with(
        "No room for another chat: 1 chat is open (1 of them starting), and the limit is 1."
    ));
    assert_eq!(host.lock().unwrap().chat_spawning.len(), 1);
}

#[test]
fn last_slot_is_reserved_atomically_until_its_owner_finishes() {
    let host = host();
    host.lock().unwrap().native_chat_capacity = 1;
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let (ready, results) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Arc::new(std::sync::Mutex::new(released));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let host = host.clone();
            let barrier = barrier.clone();
            let ready = ready.clone();
            let released = released.clone();
            thread::spawn(move || {
                barrier.wait();
                let reservation = Reservation::new(&host, &session());
                ready.send(reservation.is_ok()).unwrap();
                if reservation.is_ok() {
                    released.lock().unwrap().recv().unwrap();
                }
                drop(reservation);
            })
        })
        .collect();
    barrier.wait();
    let admitted = (0..2)
        .map(|_| results.recv_timeout(Duration::from_secs(2)).unwrap())
        .filter(|admitted| *admitted)
        .count();
    release.send(()).unwrap();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(admitted, 1);
    assert_eq!(usage(&host.lock().unwrap()), 0);
}

#[test]
fn proved_automation_stop_releases_capacity_without_erasing_failure() {
    let host = host();
    let mut state = host.lock().unwrap();
    state.native_chat_capacity = 1;
    let source = session();
    let handle = Handle::fixture_failed_remote();
    let diagnostic = handle
        .failure()
        .expect("failure fixture must retain its diagnostic");
    let instance = uuid::Uuid::new_v4();
    state.chats.insert(source.id, {
        let __exec_instance = instance;
        let __session = source.clone();
        let __handle = handle;
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: true,
            stream: __stream,
        }
    });
    assert_eq!(usage(&state), 1);
    assert!(
        state
            .mark_automation_chat_stopped(source.id, uuid::Uuid::new_v4())
            .is_err()
    );
    assert_eq!(usage(&state), 1);

    state
        .mark_automation_chat_stopped(source.id, instance)
        .unwrap();
    assert_eq!(usage(&state), 0);
    assert_eq!(
        state.chats[&source.id].handle().failure().as_deref(),
        Some(diagnostic.as_str())
    );
    assert_eq!(
        status_from_state(&state).residents[0].status,
        "stopped (no slot)"
    );

    state
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(uuid::Uuid::new_v4());
    state.chat_added(source.id);
    assert_eq!(
        usage(&state),
        1,
        "a replacement requires its own exact stop"
    );
    state
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(instance);
    assert_eq!(
        usage(&state),
        1,
        "publishing the replacement prunes the old stop"
    );
    state
        .mark_automation_chat_stopped(source.id, instance)
        .unwrap();
    let removed = state.remove_chat(source.id).unwrap();
    state.chats.insert(source.id, removed);
    assert_eq!(usage(&state), 1, "removing the attachment prunes its stop");
}

/// The window an ended conversation of 300 messages has of those `shown`.
fn ended_window(shown: std::ops::Range<usize>) -> chat::Snapshot {
    chat::Snapshot {
        generation: 7,
        exited: true,
        has_earlier: shown.start > 0,
        has_later: shown.end < 300,
        history: chat::HistoryExtent {
            before: shown.start as u64,
            after: 300 - shown.end as u64,
            unfetched: Some(0),
        },
        items: shown
            .map(|n| {
                Arc::new(chat::Item {
                    id: format!("message-{n}"),
                    role: chat::Role::Assistant,
                    content: chat::ItemContent::Text {
                        text: format!("Message {n}"),
                        thinking: false,
                        phase: Default::default(),
                    },
                    started_at: None,
                    at: None,
                })
            })
            .collect(),
        ..Default::default()
    }
}

/// Hosts a conversation that ended as `handle` says, with `readers` attached.
fn host_ended(
    handle: &Handle,
    readers: BTreeMap<ClientId, bool>,
) -> (SharedHost, Session, uuid::Uuid) {
    let host = host();
    let source = Session {
        id: handle.fixture_chat(),
        ..session()
    };
    let instance = uuid::Uuid::new_v4();
    let stream = crate::host::chat::presentation::ChatStream::shared(
        handle.clone(),
        instance,
        &source,
        readers,
        BTreeMap::new(),
    );
    host.lock().unwrap().chats.insert(
        source.id,
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: true,
            stream,
        },
    );
    (host, source, instance)
}

#[test]
fn a_finished_run_opens_at_its_end_and_a_parked_chat_where_it_was_left() {
    let page = ended_window;
    let handle = Handle::fixture_ended_showing(page(0..128), Some(page(172..300)));
    let (host, source, instance) = host_ended(&handle, BTreeMap::new());
    let open = || match current_session_snapshot(&host, source.clone(), handle.clone(), instance)
        .unwrap()
    {
        ServerResponse::ChatAttached { snapshot, .. } => snapshot,
        other => panic!("the chat did not open: {other:?}"),
    };
    assert_eq!(open().items, page(0..128).items);

    host.lock()
        .unwrap()
        .mark_automation_chat_stopped(source.id, instance)
        .unwrap();
    let opened = open();
    assert_eq!(opened.items, page(172..300).items);
    assert!(opened.has_earlier && !opened.has_later);
    // A reader who has the page above is sent no other, and the window that
    // opened reads the end again.
    assert!(handle.snapshot(Some(7)).is_none());
    assert_eq!(handle.snapshot(None).unwrap().items, page(172..300).items);
}

/// A lost link ends a window's connection and leaves the window the messages,
/// so that these don't have to come over the link again.
#[test]
fn a_window_that_attaches_again_is_sent_the_messages_it_lacks() {
    use crate::chat::client::{ClientHandle, Reconnect};
    use std::{
        io::{Read, Write},
        net::Shutdown,
        os::unix::net::UnixStream,
    };

    let handle = Handle::fixture_ended_showing(ended_window(20..148), None);
    let (host, mut source, _) = host_ended(&handle, BTreeMap::new());
    source.proof = Some(host.proof().clone());
    // The conversation as a window with the messages `held` has it once it is
    // attached, and what the daemon sent for that.
    let attach = |held: Option<chat::Snapshot>| {
        let (window, mut near) = UnixStream::pair().unwrap();
        let (mut far, daemon) = UnixStream::pair().unwrap();
        let mut asked = near.try_clone().unwrap();
        let mut asks = far.try_clone().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                crate::host::client::serve_fixture_user(daemon, 1, Arc::clone(&host));
            });
            scope.spawn(move || {
                let _ = std::io::copy(&mut asked, &mut asks);
                let _ = asks.shutdown(Shutdown::Write);
            });
            let sent = scope.spawn(move || {
                let mut sent = Vec::new();
                let mut piece = [0; 4096];
                while let Ok(length @ 1..) = far.read(&mut piece) {
                    sent.extend_from_slice(&piece[..length]);
                    let _ = near.write_all(&piece[..length]);
                }
                sent
            });
            let client = ClientHandle::fixture_restore_on(
                window,
                Reconnect {
                    session: source.clone(),
                    held: held.map(Arc::new),
                },
                |_| {},
            )
            .unwrap();
            let shown = client.snapshot();
            drop(client);
            (shown, sent.join().unwrap())
        })
    };
    let says = |sent: &[u8], words: &str| {
        sent.windows(words.len())
            .any(|piece| piece == words.as_bytes())
    };

    let (first, sent) = attach(None);
    assert_eq!(first.items, ended_window(20..148).items);
    assert!(says(&sent, "Message 50") && says(&sent, "Message 120"));

    let (again, sent) = attach(Some(ended_window(0..100)));
    assert_eq!(again.items, first.items);
    assert_eq!(again.history, first.history);
    assert!(!says(&sent, "Message 50") && says(&sent, "Message 120"));
}

/// A window that stayed attached has only its commands to reach the result by.
#[test]
fn a_reader_who_was_far_up_as_a_chat_ended_reaches_its_end_and_comes_back() {
    use crate::chat::Command;
    const READER: ClientId = 1;
    let page = ended_window;
    let handle = Handle::fixture_ended_showing(page(20..148), Some(page(172..300)));
    let (host, source, _) = host_ended(&handle, [(READER, true)].into());
    let ask = |command| {
        crate::host::chat::process(
            &host,
            READER,
            ClientRequest::ChatCommand {
                chat_id: source.id,
                command,
            },
        )
        .map(drop)
        .map_err(|error| error.message)
    };
    let held = std::cell::Cell::new(7);
    // What the window is sent beyond the one it holds.
    let sent = || {
        let request = ClientRequest::ChatRead {
            chat_id: source.id,
            after_generation: Some(held.get()),
        };
        let snapshot = match crate::host::chat::process(&host, READER, request).unwrap() {
            ServerResponse::ChatSnapshot { snapshot, .. } => snapshot,
            other => panic!("the reader was sent no window: {other:?}"),
        };
        if let Some(snapshot) = &snapshot {
            held.set(snapshot.generation);
        }
        snapshot
    };
    let moved_to = |shown: std::ops::Range<usize>| {
        let window = sent().expect("the window moved");
        assert_eq!(window.items, page(shown.clone()).items);
        assert_eq!(window.history, page(shown.clone()).history);
        assert_eq!(window.has_later, shown.end < 300);
        assert!(window.has_earlier);
    };
    assert!(sent().is_none(), "nobody moved it yet");

    // End.
    ask(Command::Refresh).unwrap();
    moved_to(172..300);
    // Back to where they were, and on past it.
    ask(Command::Seek { index: 147 }).unwrap();
    moved_to(20..148);
    ask(Command::Seek { index: 172 }).unwrap();
    moved_to(172..300);

    // Nothing holds these, so the window stays and says why.
    for index in [19, 148, 171] {
        assert!(
            ask(Command::Seek { index })
                .unwrap_err()
                .contains("can't be shown")
        );
    }
    // The page beside a window is refused as the pane quietly takes it.
    assert_eq!(
        ask(Command::LoadEarlier).unwrap_err(),
        "No earlier transcript is available"
    );
    ask(Command::Seek { index: 20 }).unwrap();
    moved_to(20..148);
    assert_eq!(
        ask(Command::LoadLater).unwrap_err(),
        "No newer cached transcript is available"
    );
    assert!(sent().is_none());
}

/// A helper from before the newest messages were left beside the window.
#[test]
fn an_ended_chat_without_its_newest_messages_says_so_at_its_end() {
    let handle = Handle::fixture_ended_showing(ended_window(0..128), None);
    let refused = handle.command(crate::chat::Command::Refresh).unwrap_err();
    assert!(refused.contains("can't be shown"), "{refused}");
    assert_eq!(
        handle.snapshot(None).unwrap().items,
        ended_window(0..128).items
    );
}

/// A message resumes a paused chat, and its earlier messages with it.
#[test]
fn a_chat_says_it_is_paused_only_where_a_message_resumes_it() {
    use crate::chat::{Command, failure};
    for (paused, read_only, said) in [
        (true, false, failure::HISTORY_NOT_KEPT_PAUSED),
        (true, true, failure::HISTORY_NOT_KEPT),
        (false, false, failure::HISTORY_NOT_KEPT),
    ] {
        let left = chat::Snapshot {
            provider_parked: paused,
            read_only_reason: read_only.then(|| "Read-only".into()),
            ..ended_window(20..148)
        };
        let handle = Handle::fixture_ended_showing(left, Some(ended_window(172..300)));
        let refused = handle.command(Command::Seek { index: 160 }).unwrap_err();
        assert_eq!(refused, said);
        // An older pane knows this one by its text.
        let refused = handle.command(Command::LoadEarlier).unwrap_err();
        assert_eq!(refused, "No earlier transcript is available");
    }
}

#[test]
fn failed_start_and_stale_guard_do_not_leak_or_remove_successor_reservations() {
    let host = host();
    let original = session();
    let admission = Reservation::new(&host, &original).unwrap();
    assert!(Reservation::new(&host, &original).is_err());
    let mut successor = original.clone();
    successor.launch.recipe.program = "/successor-provider".into();
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(original.id, successor.clone());
    drop(admission);
    assert_eq!(
        host.lock().unwrap().chat_spawning.get(&original.id),
        Some(&successor)
    );
    host.lock().unwrap().chat_spawning.clear();
    assert!(start(&host, 1, original, None, false, None, Default::default()).is_err());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn pending_same_conversation_is_rejected_before_another_slot_is_consumed() {
    let host = host();
    let mut first = session();
    first.launch.session_id = Some("same-provider-thread".into());
    let reservation = Reservation::new(&host, &first).unwrap();
    let mut second = first.clone();
    second.id = TerminalId::new();
    assert!(Reservation::new(&host, &second).is_err());
    assert_eq!(usage(&host.lock().unwrap()), 1);
    drop(reservation);
    assert_eq!(usage(&host.lock().unwrap()), 0);
}
fn closed_history(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
    history_reader(host, true)
}

fn history_reader(host: &SharedHost, close: bool) -> (tempfile::TempDir, Session, Handle) {
    history_reader_notifying(host, close, |_| {})
}

fn history_reader_notifying(
    host: &SharedHost,
    close: bool,
    notify: impl Fn(chat::runtime::Update) + Send + Sync + 'static,
) -> (tempfile::TempDir, Session, Handle) {
    let directory = crate::fixture_tempdir().unwrap();
    let registry =
        super::super::super::model::Registry::at(&directory.path().join("capacity-model.sqlite"))
            .unwrap();
    host.services()
        .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
    let mut source = session();
    source.proof = Some(host.lock().unwrap().proof().clone());
    source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    source.launch.recipe.working_directory = directory.path().join("missing-project");
    source.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        directory.path().join("claude").to_str().unwrap().into(),
    );
    let project: String = source
        .launch
        .recipe
        .working_directory
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcript = directory
        .path()
        .join("claude/projects")
        .join(project)
        .join(format!(
            "{}.jsonl",
            source.launch.session_id.as_ref().unwrap()
        ));
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    std::fs::write(&transcript, serde_json::json!({"type":"user","uuid":"saved-item","parentUuid":null,"sessionId":source.launch.session_id,"message":{"role":"user","content":"durable history body"}}).to_string()+"\n").unwrap();
    let (spec, mut adapter) = chat::protocol::create(&source.launch).unwrap();
    assert!(matches!(
        spec.transport,
        chat::protocol::TransportSpec::History
    ));
    let mut initial = adapter.initialize().unwrap();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start_owned(
        &host.services().chat_workers(),
        spec,
        adapter,
        initial,
        store,
        source.clone(),
        Default::default(),
        None,
        notify,
    )
    .unwrap();
    // The reader publishes its read-only reason and its exit as separate
    // events of one frame, and a snapshot can fall between them. Release
    // inspection requires both, so wait for the last.
    crate::test_timing::wait_for("history initialization to complete", || {
        handle
            .snapshot(None)
            .filter(|snapshot| snapshot.read_only_reason.is_some() && snapshot.exited)
    });
    if close {
        handle.close().unwrap();
    }
    host.lock()
        .unwrap()
        .chats
        .insert(source.id, resident(&source, &handle));
    (directory, source, handle)
}

fn resident(source: &Session, handle: &Handle) -> Record {
    Record {
        console_recipe: None,
        paired_terminal: None,
        source_process: None,
        completion_observed: true,
        stream: crate::host::chat::presentation::ChatStream::shared(
            handle.clone(),
            uuid::Uuid::new_v4(),
            source,
            BTreeMap::new(),
            BTreeMap::new(),
        ),
    }
}

/// The checkpoint omits saved history. A resident reader still has a
/// worker and a removed one can still have a handle outside HostState.
#[test]
fn upgrade_joins_readers_outside_the_checkpoint_before_publishing_ready() {
    use crate::upgrade::handoff::{Phase, Store};
    if !crate::host::state::tests::upgrade_fixture_in_fresh_process() {
        return;
    }
    for removed in [false, true] {
        let host = host();
        let (directory, source, reader) = history_reader(&host, false);
        if removed {
            let record = host.lock().unwrap().remove_chat(source.id).unwrap();
            drop(record);
        }
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        let checkpoint = directory.path().join("checkpoint");
        crate::host::state::prepare_upgrade_with(&host, capability, || Store::open(&checkpoint))
            .unwrap();
        let store = Store::open(&checkpoint).unwrap();
        assert!(store.load().unwrap().unwrap().chats.is_empty());
        // A still-held, removed reader cannot settle before this deadline.
        // Its late drop must not let this attempt publish Ready.
        let result = crate::host::finish_chat_shutdown_until(&host, Instant::now());
        let phase = store.load().unwrap().unwrap().phase;
        if removed {
            assert!(result.unwrap_err().contains("still shutting down"));
            assert_eq!(phase, Phase::Prepared);
            drop(reader);
            host.services()
                .chat_workers()
                .wait_until(Instant::now() + Duration::from_secs(10))
                .unwrap();
            assert_eq!(store.load().unwrap().unwrap().phase, Phase::Prepared);
        } else {
            result.unwrap();
            assert!(reader.is_completed());
            assert_eq!(phase, Phase::Ready);
        }
    }
}

/// A reader only shows what is saved, so its failure leaves nothing running
/// that an update could lose.
#[test]
fn a_saved_chat_whose_reader_panicked_does_not_stop_an_update() {
    use crate::upgrade::handoff::{Phase, Store};
    use std::sync::atomic::{AtomicBool, Ordering};
    if !crate::host::state::tests::upgrade_fixture_in_fresh_process() {
        return;
    }
    for removed in [false, true] {
        let host = host();
        let armed = Arc::new(AtomicBool::new(false));
        let fails = armed.clone();
        let (directory, source, reader) = history_reader_notifying(&host, false, move |_| {
            if fails.load(Ordering::Acquire) {
                panic!("fixture reader update");
            }
        });
        armed.store(true, Ordering::Release);
        if removed {
            let record = host.lock().unwrap().remove_chat(source.id).unwrap();
            drop(record);
            drop(reader);
            crate::test_timing::eventually("the dropped reader to be joined", || {
                host.services().chat_workers().pending() == 0
            });
        }
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        let checkpoint = directory.path().join("checkpoint");
        crate::host::state::prepare_upgrade_with(&host, capability, || Store::open(&checkpoint))
            .unwrap();
        crate::host::finish_chat_shutdown(&host).unwrap();
        let store = Store::open(&checkpoint).unwrap();
        assert_eq!(store.load().unwrap().unwrap().phase, Phase::Ready);
    }
}

/// Handing over would fail on such a worker, after this daemon could no
/// longer go on. So nothing is prepared, and it does go on.
#[cfg(target_os = "linux")]
#[test]
fn an_update_is_refused_before_it_starts_when_a_provider_may_still_run() {
    use crate::upgrade::handoff::Store;
    /// Holds its worker, once the provider has said which process it is.
    struct Held(
        crossbeam_channel::Sender<libc::pid_t>,
        crossbeam_channel::Receiver<()>,
    );
    impl chat::protocol::Adapter for Held {
        fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<chat::protocol::Step, String> {
            Err("no commands in this fixture".into())
        }
        fn receive(&mut self, frame: serde_json::Value) -> Result<chat::protocol::Step, String> {
            let _ = self.0.send(frame["pid"].as_i64().unwrap() as _);
            let _ = self.1.recv_timeout(crate::test_timing::EVENTUALLY);
            Ok(Default::default())
        }
    }
    if !crate::host::state::tests::upgrade_fixture_in_fresh_process() {
        return;
    }
    for removed in [false, true] {
        let host = host();
        let directory = crate::fixture_tempdir().unwrap();
        let mut source = session();
        source.proof = Some(host.lock().unwrap().proof().clone());
        source.launch.recipe.working_directory = directory.path().into();
        let spec = chat::protocol::ProcessSpec {
            stdout_noise: None,
            followed: false,
            execution: None,
            messages: None,
            unset_environment: Default::default(),
            transport: chat::protocol::TransportSpec::JsonLines,
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "echo \"{\\\"pid\\\":$$}\"; exec cat".into()],
            working_directory: directory.path().into(),
            environment: Default::default(),
        };
        let mut initial = Default::default();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let (started, starting) = crossbeam_channel::bounded(1);
        let (resume, held) = crossbeam_channel::bounded(1);
        let handle = Handle::start_owned(
            &host.services().chat_workers(),
            spec,
            Box::new(Held(started, held)),
            initial,
            store,
            source.clone(),
            Default::default(),
            None,
            |_| {},
        )
        .unwrap();
        // The worker finds its provider's process collected by something
        // else, and can no longer tell whether what that started has ended.
        let pid = starting
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        // SAFETY: the provider is this process's own unreaped child.
        unsafe {
            assert_eq!(libc::kill(pid, libc::SIGKILL), 0);
            assert_eq!(libc::waitpid(pid, std::ptr::null_mut(), 0), pid);
        }
        drop(resume);
        if removed {
            drop(handle);
        } else {
            host.lock()
                .unwrap()
                .chats
                .insert(source.id, resident(&source, &handle));
        }
        crate::test_timing::eventually("the worker to report its failure", || {
            host.services().chat_workers().confirmed().is_err()
        });

        let review = crate::host::state::update::inspect(
            &host,
            crate::update::impact::Policy::Interrupt,
            false,
        )
        .unwrap();
        assert!(
            review
                .blockers
                .contains(&crate::update::impact::PROVIDER_UNCONFIRMED.to_owned()),
            "{:?}",
            review.blockers
        );
        let capability = host
            .lock()
            .unwrap()
            .shutdown_preflight(Instant::now())
            .unwrap()
            .capability;
        let checkpoint = directory.path().join("checkpoint");
        let refusal = crate::host::state::prepare_upgrade_with(&host, capability, || {
            Store::open(&checkpoint)
        })
        .unwrap_err();
        assert!(
            refusal.message.contains("could not be confirmed stopped"),
            "{refusal:?}"
        );
        assert!(!host.lock().unwrap().shutting_down());
        assert!(Store::open(&checkpoint).unwrap().load().unwrap().is_none());
    }
}

/// Ordinary exit can retry after a timeout. Removing the inventory record
/// is not itself proof that the worker or its last update finished.
#[test]
fn shutdown_keeps_a_removed_reader_until_its_last_handle_is_joined() {
    let host = host();
    let (_directory, source, reader) = history_reader(&host, false);
    let record = host.lock().unwrap().remove_chat(source.id).unwrap();
    drop(record);
    assert!(crate::host::finish_chat_shutdown_until(&host, Instant::now()).is_err());
    assert_eq!(host.services().chat_workers().pending(), 1);
    drop(reader);
    crate::host::finish_chat_shutdown(&host).unwrap();
    assert_eq!(host.services().chat_workers().pending(), 0);
}

#[test]
fn update_reviews_a_live_terminal_under_a_history_readers_id() {
    use crate::model::{LaunchRecipe, TerminalContinuity, TerminalSession};
    use crate::update::impact::{Policy, SessionKind};

    let host = host();
    let (directory, source, reader) = history_reader(&host, false);
    let launch = LaunchRecipe {
        program: "/bin/sleep".into(),
        arguments: vec!["60".into()],
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    };
    crate::host::state::spawn_terminal(
        &host,
        71,
        TerminalSession {
            id: source.id,
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        },
        Default::default(),
    )
    .unwrap();
    let terminal = host.lock().unwrap().terminals[&source.id].handle.clone();
    let review = host
        .lock()
        .unwrap()
        .upgrade_impact(Policy::Interrupt)
        .unwrap();
    assert!(!terminal.is_completed());
    terminal.shutdown().unwrap();
    reader.close().unwrap();
    assert_eq!(review.sessions.len(), 1, "{:?}", review.sessions);
    assert_eq!(review.sessions[0].id, source.id);
    assert_eq!(review.sessions[0].kind, SessionKind::Terminal);
}

#[test]
fn pending_recovery_rejects_close_without_stopping_retained_actor() {
    let host = host();
    let (_directory, source, handle) = history_reader(&host, false);
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .stream()
        .subscribers
        .insert(7, false);
    let admission = Reservation::new(&host, &source).unwrap();
    let failure = process(&host, 7, ClientRequest::ChatClose { chat_id: source.id }).unwrap_err();
    assert!(failure.message.contains("starting or closing"));
    assert!(
        !handle.is_completed(),
        "recovery's retained reader must not be stopped"
    );
    assert!(
        host.lock().unwrap().chats[&source.id]
            .handle()
            .same_actor(&handle)
    );
    assert!(host.lock().unwrap().chat_spawning.contains_key(&source.id));
    let failure = close_terminal_actor(&host, source.id, &handle).unwrap_err();
    assert!(failure.message.contains("starting or closing"));
    assert!(
        !handle.is_completed(),
        "terminal close must preserve the same recovery reader"
    );
    assert!(
        host.lock().unwrap().chats[&source.id]
            .handle()
            .same_actor(&handle)
    );
    drop(admission);
    handle.close().unwrap();
}

#[test]
fn close_fences_replacement_before_retirement_and_after_resident_removal() {
    let host = host();
    let (_directory, source, handle) = history_reader(&host, false);
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .stream()
        .subscribers
        .insert(0, false);
    let registry = host.services().execution_registry().unwrap();
    // This is the shared close handler. What a request looks up before it,
    // such as the permission mode to keep, reads the registry too, and retires
    // nothing.
    // Hold the real preflight boundary: close must reserve before waiting
    // on durable retirement, so replacement cannot run provider setup.
    let locked = registry.lock().unwrap();
    let closing_host = host.clone();
    let id = source.id;
    let close = thread::spawn(move || commands::close_attached(&closing_host, 0, id, true));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.lock().unwrap().chat_spawning.contains_key(&id) {
        assert!(
            Instant::now() < deadline,
            "close did not reserve before retirement preflight"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(Reservation::new(&host, &source).is_err());
    assert!(!handle.is_completed());
    drop(locked);
    assert!(matches!(
        close.join().unwrap().unwrap(),
        ServerResponse::ChatClosed { .. }
    ));
    assert!(!host.lock().unwrap().chats.contains_key(&id));
    assert!(host.lock().unwrap().chat_spawning.is_empty());

    // The same lease must survive the final resident-removal boundary.
    // Otherwise a new same-ID authority could be minted before retired().
    let lease = {
        let mut state = host.lock().unwrap();
        Reservation::closing(&host, &mut state, &source).unwrap()
    };
    let failure = start(
        &host,
        7,
        source.clone(),
        None,
        false,
        None,
        Default::default(),
    )
    .unwrap_err();
    assert!(failure.message.contains("starting or closing"));
    drop(lease);
    assert!(Reservation::new(&host, &source).is_ok());
}

#[test]
fn recovery_reservation_counts_existing_resident_once_above_lowered_limit() {
    let host = host();
    let (directory, source, _) = closed_history(&host);
    let mut admission = Reservation::new(&host, &source).unwrap();
    assert!(admission.is_some());
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        Reservation::install(&mut admission, &host, &mut state, &source).unwrap();
        // Even an unclaimed context is custody until its exact owner
        // reconciles it; a cached NoProvider outcome is not a release.
        let context =
            Arc::new(chat::protocol::ExecutionContext::capture(directory.path()).unwrap());
        state.native_actor_startups.insert(
            source.id,
            retained_actor::Startup {
                local: false,
                owned_codex: None,
                source: source.clone(),
                requested: source.clone(),
                context,
                failed_close: None,
            },
        );
        assert_eq!(usage(&state), 1);
        assert_eq!(status_from_state(&state).spawning, 1);
        assert!(require_available(&state).is_err());
    }
    drop(admission);
    assert!(host.lock().unwrap().chats.contains_key(&source.id));
}
#[test]
fn refusal_leads_with_what_happened_and_names_the_next_step() {
    let text = refusal(128, 0, 128);
    let (headline, detail) = text.split_once("\n\n").unwrap();
    assert_eq!(
        headline,
        "No room for another chat: 128 chats are open, and the limit is 128."
    );
    assert!(headline.chars().count() <= 160);
    assert!(detail.starts_with("Close a chat you have finished with, then try again;"));
    assert!(detail.contains("`cagents chat capacity` lists the open ones"));
    assert!(detail.ends_with("run `cagents chat capacity set 160`."));
    // A lowered limit suggests room above what already runs.
    assert!(refusal(130, 2, 1).contains("(2 of them starting), and the limit is 1."));
    assert!(refusal(130, 2, 1).contains("set 162`"));
    let maximum = crate::native_chat_capacity::MAX_LIMIT as usize;
    assert!(!refusal(maximum, 0, maximum).contains("capacity set"));
}

#[test]
fn history_readers_hold_no_slot() {
    let host = host();
    let (_directory, source, _handle) = closed_history(&host);
    let mut state = host.lock().unwrap();
    state.native_chat_capacity = 1;
    assert_eq!(usage(&state), 0);
    assert!(require_available(&state).is_ok());
    let status = status_from_state(&state);
    assert_eq!((status.used, status.resident), (0, 0));
    assert_eq!(status.residents.len(), 1);
    assert_eq!(status.residents[0].chat_id, source.id);
}

#[test]
fn a_writer_replacing_a_history_reader_needs_a_free_slot() {
    let host = host();
    let (_directory, source, _handle) = closed_history(&host);
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        let occupied = session();
        state.chat_spawning.insert(occupied.id, occupied);
    }
    let refused = Reservation::new(&host, &source).err().unwrap();
    assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity);
    host.lock().unwrap().chat_spawning.clear();
    let admitted = Reservation::new(&host, &source).unwrap();
    assert!(admitted.is_some());
    assert_eq!(usage(&host.lock().unwrap()), 1);
}

#[test]
fn a_full_daemon_refuses_unreserved_native_adoption_over_a_history_reader() {
    let host = host();
    let (_directory, source, reader) = closed_history(&host);
    let mut retained = source.clone();
    retained.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let occupied = session();
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        state.chat_spawning.insert(occupied.id, occupied);
    }
    let refusal =
        super::super::native_recovery::restore_with_admission_for_start(&host, 1, &retained, None)
            .unwrap_err();
    assert_eq!(refusal.code, ProtocolErrorCode::ChatCapacity);
    let state = host.lock().unwrap();
    assert!(state.chats[&source.id].handle().same_actor(&reader));
    assert!(!state.chat_spawning.contains_key(&source.id));
    assert_eq!(usage(&state), 1);
}

fn hold_agent(state: &mut HostState, source: &Session, helper: i32) {
    use crate::daemon::holder_registry::Process;
    state.hold_agent(
        source.id,
        super::super::super::state::HeldAgent {
            agent: None,
            title: None,
            reason: "the console did not start".into(),
            helper: Process::read(helper).unwrap_or(Process {
                pid: helper,
                start: 1,
            }),
            sources: vec![source.clone()],
            runs: None,
        },
    );
}

#[test]
fn a_held_agent_keeps_one_place_until_it_is_closed_or_its_helper_dies() {
    let host = host();
    let source = session();
    let running = std::process::id() as i32;
    let mut state = host.lock().unwrap();
    state.native_chat_capacity = 1;
    hold_agent(&mut state, &source, running);
    assert_eq!(usage(&state), 1);
    let refused = require_available(&state).unwrap_err();
    assert_eq!(refused.code, ProtocolErrorCode::ChatCapacity);
    let status = status_from_state(&state);
    assert_eq!((status.used, status.resident), (1, 1));
    assert_eq!(status.residents.len(), 1);
    assert_eq!(status.residents[0].chat_id, source.id);
    assert_eq!(status.residents[0].status, "console disconnected");

    // Failing to reconnect again doesn't take another, nor does the attempt.
    hold_agent(&mut state, &source, running);
    assert_eq!(usage(&state), 1);
    state.chat_spawning.insert(source.id, source.clone());
    assert_eq!(usage(&state), 1);
    let status = status_from_state(&state);
    assert_eq!((status.used, status.resident), (1, 0));
    state.chat_spawning.clear();

    state.settle_native_adoption(source.id);
    assert_eq!(usage(&state), 0);
    assert!(require_available(&state).is_ok());

    hold_agent(&mut state, &source, i32::MAX - 1);
    assert_eq!(usage(&state), 0, "a dead helper runs no provider");
    assert!(status_from_state(&state).residents.is_empty());
}

#[test]
fn a_full_daemon_still_reconnects_a_held_agent_and_adopts_other_retained_ones() {
    let host = host();
    let mut held = session();
    held.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut retained = session();
    retained.native_continuity = held.native_continuity.clone();
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        hold_agent(&mut state, &held, std::process::id() as i32);
    }
    let restore = |source: &Session| {
        super::super::native_recovery::restore_with_admission_for_start(&host, 1, source, None)
            .unwrap_err()
    };
    // Neither has a helper to authenticate here, so each fails after the
    // limit was judged.
    for source in [&retained, &held] {
        let failed = restore(source);
        assert_ne!(failed.code, ProtocolErrorCode::ChatCapacity, "{failed:?}");
    }
    // Chats opened since then fill the daemon, and only the held agent, which
    // kept its place, may still come back.
    let occupied = session();
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(occupied.id, occupied);
    let failed = restore(&held);
    assert_ne!(failed.code, ProtocolErrorCode::ChatCapacity, "{failed:?}");
    assert_eq!(restore(&retained).code, ProtocolErrorCode::ChatCapacity);
    let state = host.lock().unwrap();
    assert!(state.held_agent(held.id).is_some());
    assert_eq!(usage(&state), 2);
}

#[test]
fn a_full_daemon_still_admits_a_history_reader() {
    let host = host();
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        let occupied = session();
        state.chat_spawning.insert(occupied.id, occupied);
    }
    let mut saved = session();
    saved.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    assert_eq!(
        Reservation::new(&host, &saved).err().unwrap().code,
        ProtocolErrorCode::ChatCapacity
    );
    assert!(Reservation::for_history(&host, &saved).unwrap().is_some());
}

/// A saved Claude conversation, and a reader of it under its own fresh ID.
fn saved_and_reader() -> (Session, Session) {
    let mut saved = session();
    saved.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    let reader = under_another_id(&saved);
    (saved, reader)
}

fn under_another_id(source: &Session) -> Session {
    Session {
        id: TerminalId::new(),
        ..source.clone()
    }
}

#[test]
fn a_reader_opens_while_its_conversation_starts() {
    let host = host();
    let (saved, reader) = saved_and_reader();
    let starting = Reservation::new(&host, &saved).unwrap().unwrap();
    let reading = Reservation::for_history(&host, &reader).unwrap().unwrap();
    assert!(starting.holds(&host.lock().unwrap(), saved.id));

    // The page opened, or failed to: the start is still under way.
    drop(reading);
    {
        let state = host.lock().unwrap();
        assert!(starting.holds(&state, saved.id));
        assert!(!state.chat_spawning.contains_key(&reader.id));
    }
    assert!(
        Reservation::new(&host, &under_another_id(&saved)).is_err(),
        "the start still keeps out another"
    );
    drop(starting);
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn a_conversation_starts_while_its_reader_opens() {
    let host = host();
    let (saved, reader) = saved_and_reader();
    let reading = Reservation::for_history(&host, &reader).unwrap().unwrap();
    let starting = Reservation::new(&host, &saved).unwrap().unwrap();
    // Publishing the started chat judges this again.
    assert!(!starting_elsewhere(&host.lock().unwrap(), &saved));

    drop(starting);
    assert!(reading.holds(&host.lock().unwrap(), reader.id));
    drop(reading);
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

#[test]
fn two_starts_of_a_conversation_refuse_each_other_beside_its_reader() {
    let host = host();
    let (saved, reader) = saved_and_reader();
    let other = under_another_id(&saved);
    let refuses = |session: &Session| {
        let refused = Reservation::new(&host, session).err().unwrap();
        assert!(refused.retryable, "{refused:?}");
        assert!(starting_elsewhere(&host.lock().unwrap(), session));
    };
    for reader_first in [true, false] {
        let read = || Reservation::for_history(&host, &reader).unwrap().unwrap();
        let before = reader_first.then(read);
        let starting = Reservation::new(&host, &saved).unwrap().unwrap();
        let after = (!reader_first).then(read);
        refuses(&other);
        drop((before, after));
        refuses(&other);
        drop(starting);
        assert!(host.lock().unwrap().chat_spawning.is_empty());
    }
    // A chat's own ID stays exclusive, whoever holds it.
    let _reading = Reservation::for_history(&host, &reader).unwrap();
    assert!(Reservation::new(&host, &reader).is_err());
    assert!(Reservation::for_history(&host, &reader).is_err());
}

#[test]
fn a_failed_start_leaves_the_reader_opening_beside_it() {
    let host = host();
    let (_directory, source, _handle) = closed_history(&host);
    // The saved directory exists again, so this attempts a writer, whose
    // absent program fails it after reservation.
    std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
    let reader = under_another_id(&source);
    let reading = Reservation::for_history(&host, &reader).unwrap().unwrap();
    let failed = start(
        &host,
        1,
        source.clone(),
        None,
        false,
        None,
        Default::default(),
    )
    .err()
    .unwrap();
    assert!(!failed.message.contains("already starting"), "{failed:?}");
    let state = host.lock().unwrap();
    assert!(!state.chat_spawning.contains_key(&source.id));
    assert!(reading.holds(&state, reader.id));
}

#[test]
fn an_opening_reader_leaves_the_last_slot_to_the_start_beside_it() {
    let host = host();
    host.lock().unwrap().native_chat_capacity = 1;
    let (saved, reader) = saved_and_reader();
    let reading = Reservation::for_history(&host, &reader).unwrap();
    {
        let state = host.lock().unwrap();
        let status = status_from_state(&state);
        assert_eq!((status.used, status.spawning), (0, 0));
        require_available(&state).unwrap();
    }
    let starting = Reservation::new(&host, &saved).unwrap();
    assert_eq!(usage(&host.lock().unwrap()), 1);
    assert_eq!(
        Reservation::new(&host, &session()).err().unwrap().code,
        ProtocolErrorCode::ChatCapacity
    );
    drop(reading);
    assert_eq!(usage(&host.lock().unwrap()), 1);
    // With every slot taken, the page still opens.
    assert!(Reservation::for_history(&host, &reader).unwrap().is_some());
    drop(starting);
    assert_eq!(usage(&host.lock().unwrap()), 0);
}

#[test]
fn a_reader_under_a_chats_id_does_not_hide_the_place_that_chat_keeps() {
    let host = host();
    let held = session();
    let (saved, _) = saved_and_reader();
    let readings = {
        let mut state = host.lock().unwrap();
        hold_agent(&mut state, &held, std::process::id() as i32);
        leave_unconfirmed_startup(&mut state, &saved);
        assert_eq!(usage(&state), 2);
        [&held, &saved].map(|source| Reservation::reading(&host, &mut state, source).unwrap())
    };
    {
        let state = host.lock().unwrap();
        assert_eq!(usage(&state), 2);
        assert_eq!(pending(&state), 1);
    }
    drop(readings);
}

/// A failed start whose provider may still be running.
fn leave_unconfirmed_startup(state: &mut HostState, source: &Session) {
    state.native_actor_startups.insert(
        source.id,
        retained_actor::Startup {
            local: true,
            owned_codex: None,
            source: source.clone(),
            requested: source.clone(),
            context: Arc::new(chat::protocol::ExecutionContext::default()),
            failed_close: None,
        },
    );
}

#[test]
fn a_reader_opens_beside_an_unconfirmed_startup_that_keeps_out_another_writer() {
    let host = host();
    let (saved, reader) = saved_and_reader();
    leave_unconfirmed_startup(&mut host.lock().unwrap(), &saved);
    let _reading = Reservation::for_history(&host, &reader).unwrap().unwrap();
    for writer in [&saved, &under_another_id(&saved)] {
        let refused = Reservation::new(&host, writer).err().unwrap();
        assert!(refused.message.contains("unconfirmed"), "{refused:?}");
    }
    assert!(Reservation::for_history(&host, &saved).is_err());
}

#[test]
fn releasing_a_reader_leaves_its_conversation_free_to_start() {
    let host = host();
    let (_directory, source, _handle) = closed_history(&host);
    host.lock().unwrap().native_chat_capacity = 1;
    let inspection = inspect(&host, source.id).unwrap();
    let release = PendingRelease::reserve(&host, &inspection).unwrap();
    {
        let status = status_from_state(&host.lock().unwrap());
        assert_eq!((status.used, status.spawning), (0, 0));
        assert_eq!(status.residents[0].status, "saved history only (no slot)");
        assert!(status.residents[0].release_blocked.is_some());
    }
    let starting = under_another_id(&source);
    let reservation = Reservation::new(&host, &starting).unwrap().unwrap();
    drop(release.close_worker(&host).unwrap().finish(&host).unwrap());
    let state = host.lock().unwrap();
    assert!(!state.chats.contains_key(&source.id));
    assert!(!state.chat_spawning.contains_key(&source.id));
    assert!(reservation.holds(&state, starting.id));
}

#[test]
fn failed_exact_recovery_keeps_the_previous_history_reader() {
    let host = host();
    let (_directory, source, handle) = closed_history(&host);
    // The saved directory now exists, so this exact descriptor attempts a
    // writer rather than a history reader. Its deliberately absent program
    // fails after reservation, without invoking an external provider.
    std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
    host.lock().unwrap().native_chat_capacity = 1;
    assert!(
        start(
            &host,
            1,
            source.clone(),
            None,
            false,
            None,
            Default::default()
        )
        .is_err()
    );
    let state = host.lock().unwrap();
    assert!(state.chats[&source.id].handle().same_actor(&handle));
    assert!(state.chat_spawning.is_empty());
    assert_eq!(usage(&state), 0);
}
#[test]
fn release_dry_run_and_exact_nonce_preserve_history_and_successor() {
    let host = host();
    let (_directory, source, handle) = closed_history(&host);
    let inspection = inspect(&host, source.id).unwrap();
    assert_eq!(inspection.release_blocked, None);
    release(&host, &inspection.proof, true).unwrap();
    assert!(host.lock().unwrap().chats.contains_key(&source.id));
    let mut stale_generation = inspection.proof.clone();
    stale_generation.generation += 1;
    assert!(release(&host, &stale_generation, false).is_err());
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_execution_instance_for_test(uuid::Uuid::new_v4());
    assert!(release(&host, &inspection.proof, false).is_err());
    let fresh = inspect(&host, source.id).unwrap();
    release(&host, &fresh.proof, false).unwrap();
    assert!(!host.lock().unwrap().chats.contains_key(&source.id));
    drop(handle);
    let (_, mut adapter) = chat::protocol::create(&fresh.proof.session.launch).unwrap();
    let loaded = adapter.initialize().unwrap();
    assert!(
        loaded
            .events
            .iter()
            .any(|event| matches!(event, chat::Event::History { items, .. } if !items.is_empty()))
    );
}

#[test]
fn release_refuses_attached_transition_and_missing_provider_history() {
    let host = host();
    let (directory, source, _handle) = closed_history(&host);
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .stream()
        .subscribers
        .insert(4, false);
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("attached")
    );
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .stream()
        .subscribers
        .clear();
    host.lock()
        .unwrap()
        .chat_spawning
        .insert(source.id, source.clone());
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("transition")
    );
    host.lock().unwrap().chat_spawning.clear();
    std::fs::remove_dir_all(directory.path().join("claude")).unwrap();
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("history")
    );
    assert!(host.lock().unwrap().chats.contains_key(&source.id));
}
#[test]
fn exact_recovery_has_one_reservation_and_rejects_the_second_before_setup() {
    let host = host();
    let (_directory, source, _) = closed_history(&host);
    host.lock().unwrap().native_chat_capacity = 1;
    let first = Reservation::new(&host, &source).unwrap();
    assert!(first.is_some());
    assert!(Reservation::new(&host, &source).is_err());
    assert_eq!(usage(&host.lock().unwrap()), 1);
    drop(first);
    assert!(Reservation::new(&host, &source).unwrap().is_some());
}

#[test]
fn live_read_only_paging_worker_can_be_released_without_provider_execution() {
    let host = host();
    let (_directory, source, handle) = history_reader(&host, false);
    assert!(!handle.is_completed());
    assert!(!handle.owns_work());
    let inspection = inspect(&host, source.id).unwrap();
    assert_eq!(inspection.release_blocked, None);
    release(&host, &inspection.proof, false).unwrap();
    assert!(handle.is_completed());
    assert!(!host.lock().unwrap().chats.contains_key(&source.id));
    let (_, mut adapter) = chat::protocol::create(&source.launch).unwrap();
    assert!(!adapter.initialize().unwrap().events.is_empty());
}

fn live_history_writer(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
    struct Idle;
    impl chat::protocol::Adapter for Idle {
        fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
    }
    let (directory, source, _) = closed_history(host);
    let mut recipe = source.launch.recipe.clone();
    recipe.program = "/bin/cat".into();
    recipe.working_directory = std::env::current_dir().unwrap();
    let spec = chat::protocol::ProcessSpec::from(&recipe);
    let (_, mut history) = chat::protocol::create_history(&source.launch).unwrap();
    let item = history
        .initialize()
        .unwrap()
        .events
        .into_iter()
        .find_map(|event| {
            if let chat::Event::History { items, .. } = event {
                items.into_iter().next()
            } else {
                None
            }
        })
        .expect("nonempty saved history");
    // Observing an otherwise identical item live stamps local times. These
    // are resident data too and must not be silently discarded on release.
    let mut initial = chat::protocol::Step {
        events: vec![chat::Event::Item(item)],
        ..Default::default()
    };
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(
        spec,
        Box::new(Idle),
        initial,
        store,
        source.launch.session_id.clone(),
        |_| {},
    )
    .unwrap();
    host.lock()
        .unwrap()
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_handle_for_test(handle.clone());
    (directory, source, handle)
}

#[test]
fn live_writers_are_protected_and_completed_writers_require_full_coverage() {
    let host = host();
    let (_directory, source, handle) = live_history_writer(&host);
    assert!(Reservation::new(&host, &source).is_err());
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("owns")
    );
    handle.close().unwrap();
    assert!(!handle.owns_work());
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("cover")
    );
    assert!(host.lock().unwrap().chats.contains_key(&source.id));
}

fn completed_writer(host: &SharedHost) -> (tempfile::TempDir, Session, Handle) {
    use std::os::unix::fs::PermissionsExt;
    let (directory, mut source, _) = closed_history(host);
    std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
    let program = directory.path().join("completed-provider");
    // A real pipe transport acknowledges initialization and exits normally.
    // Its transcript comes from the real Claude history adapter, not a
    // hand-built Store or a history reader relabeled as a writer.
    std::fs::write(
        &program,
        r#"#!/bin/sh
read -r initialization
id=${initialization#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    source.launch.recipe.program = program.to_string_lossy().into_owned();
    // Enter through the real daemon start path: ordinary UI writers also
    // receive a self-delegation capability, even without a managed Agent.
    let old = host.lock().unwrap().chats.remove(&source.id).unwrap();
    drop(old);
    let ServerResponse::ChatAttached { session, .. } = process_inner(
        host,
        73,
        ClientRequest::ChatStart {
            session: source,
            source: None,
            terminate_source: false,
            execution_environment: Default::default(),
        },
    )
    .unwrap() else {
        panic!("writer start response")
    };
    let source = session;
    let handle = host.lock().unwrap().chats[&source.id].handle();
    let registry = super::super::super::agent_execution::registry(host).unwrap();
    assert!(
        registry
            .lock()
            .unwrap()
            .retained_agent_authority_source(source.id)
            .unwrap()
            .is_some(),
        "real startup must register self authority; a manually constructed actor misses this contract"
    );
    assert!(
        registry
            .lock()
            .unwrap()
            .agent_for_session(source.id)
            .unwrap()
            .is_none()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_completed() {
        assert!(Instant::now() < deadline, "writer did not finish teardown");
        thread::sleep(Duration::from_millis(5));
    }
    handle.close().unwrap();
    assert!(!handle.is_read_only_history());
    assert!(
        !handle.owns_work(),
        "writer cleanup: {:?}",
        handle.failure()
    );
    let snapshot = handle.snapshot(None).unwrap();
    assert!(snapshot.exited);
    assert!(snapshot.read_only_reason.is_none());
    assert!(snapshot.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "durable history body")));
    assert!(
        inspect(host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("attached")
    );
    process_inner(host, 73, ClientRequest::ChatDetach { chat_id: source.id }).unwrap();
    (directory, source, handle)
}

#[test]
fn update_review_blocks_a_pending_return_after_the_provider_stops() {
    use crate::update::impact::{Disposition, Policy, SessionCause};

    let host = host();
    let (_directory, source, handle) = completed_writer(&host);
    assert!(!handle.owns_work());
    let mut state = host.lock().unwrap();
    // The provider closed and its terminal is still starting, or may still
    // run, so the original record owns the pending handoff.
    state
        .chats
        .get_mut(&source.id)
        .unwrap()
        .set_returning_terminal(true);
    let review = state.upgrade_impact(Policy::Interrupt).unwrap();
    assert!(review.blocked());
    assert_eq!(review.sessions.len(), 1, "{:?}", review.sessions);
    let chat = &review.sessions[0];
    assert_eq!(chat.id, source.id);
    assert_eq!(chat.disposition, Disposition::Blocked);
    assert_eq!(chat.reason, SessionCause::ReturningToTerminal);
}

#[test]
fn a_stopped_writer_holds_no_slot_and_resumes_through_admission() {
    let host = host();
    let (_directory, source, _handle) = completed_writer(&host);
    {
        let mut state = host.lock().unwrap();
        state.native_chat_capacity = 1;
        assert!(!holding(&state, &source.id));
        assert_eq!(usage(&state), 0);
        let status = status_from_state(&state);
        assert_eq!((status.used, status.resident), (0, 0));
        assert_eq!(status.residents[0].status, "stopped (no slot)");
        let occupied = session();
        state.chat_spawning.insert(occupied.id, occupied);
    }
    // Nothing here can be stopped to make room, so a full daemon refuses.
    assert_eq!(
        Reservation::new(&host, &source).err().unwrap().code,
        ProtocolErrorCode::ChatCapacity
    );
    host.lock().unwrap().chat_spawning.clear();
    assert!(Reservation::new(&host, &source).unwrap().is_some());
}

#[test]
fn completed_writer_release_checks_saved_bytes_and_stale_generation() {
    for changed in [false, true] {
        let host = host();
        let (_directory, source, handle) = completed_writer(&host);
        let registry = super::super::super::agent_execution::registry(&host).unwrap();
        let token = registry
            .lock()
            .unwrap()
            .retained_agent_authority(source.id)
            .unwrap();
        let inspection = inspect(&host, source.id).unwrap();
        assert!(registry.lock().unwrap().execution_origin(&token).is_ok());
        assert_eq!(inspection.release_blocked, None);
        let mut stale = inspection.proof.clone();
        stale.generation += 1;
        assert!(release(&host, &stale, false).is_err());
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
        if changed {
            std::fs::write(provider_history_path(&source), "").unwrap();
            assert!(release(&host, &inspection.proof, false).is_err());
            assert!(host.lock().unwrap().chats.contains_key(&source.id));
            assert!(handle.snapshot(None).unwrap().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == "durable history body")));
        } else {
            release(&host, &inspection.proof, false).unwrap();
            assert!(!host.lock().unwrap().chats.contains_key(&source.id));
            assert!(registry.lock().unwrap().execution_origin(&token).is_err());
        }
        if changed {
            assert!(registry.lock().unwrap().execution_origin(&token).is_ok());
        }
    }
}

fn provider_history_path(source: &Session) -> std::path::PathBuf {
    let project: String = source
        .launch
        .recipe
        .working_directory
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    std::path::PathBuf::from(&source.launch.recipe.environment["CLAUDE_CONFIG_DIR"])
        .join("projects")
        .join(project)
        .join(format!(
            "{}.jsonl",
            source.launch.session_id.as_ref().unwrap()
        ))
}

#[test]
fn truncated_or_changed_provider_history_cannot_release_the_only_cached_body() {
    for changed in ["", "changed provider body"] {
        let host = host();
        let (_directory, source, handle) = closed_history(&host);
        let proof = inspect(&host, source.id).unwrap().proof;
        let path = provider_history_path(&source);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            if changed.is_empty() {
                String::new()
            } else {
                text.replace("durable history body", changed)
            },
        )
        .unwrap();
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("does not cover")
        );
        assert!(release(&host, &proof, false).is_err());
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
        assert!(handle.snapshot(None).unwrap().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
    }
}

#[test]
fn pending_launches_and_retained_managed_authorities_block_resident_release() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    for pending in [false, true] {
        let host = host();
        let (directory, source, _) = closed_history(&host);
        let mut registry =
            super::super::super::model::Registry::at(&directory.path().join("workspace.sqlite"))
                .unwrap();
        let owned = HostedSession::Chat(source.clone());
        if pending {
            registry
                .apply(&crate::workspace_model::ModelEdit::OpenProject {
                    repository: directory.path().into(),
                    name: "Fixture".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let accepted = registry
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
                        prompt: "private pending fixture".into(),
                        idempotency_key: "pending-release-test".into(),
                    },
                    1,
                )
                .unwrap();
            registry
                .reserve_agent_launch(accepted.agent.id, &owned)
                .unwrap();
        } else {
            registry.register_agent_authority(&owned).unwrap();
        }
        assert!(registry.agent_for_session(source.id).unwrap().is_none());
        host.services()
            .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
        assert!(
            inspect(&host, source.id)
                .unwrap()
                .release_blocked
                .unwrap()
                .contains("managed agent")
        );
        assert!(host.lock().unwrap().chats.contains_key(&source.id));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn account_operation_refuses_inspection_before_opening_provider_history() {
    use std::{
        io::Read,
        os::fd::{AsRawFd, FromRawFd},
    };
    let host = host();
    let (directory, source, _) = closed_history(&host);
    let path = provider_history_path(&source);
    let other = directory.path().join("reserved-account");
    std::fs::create_dir(&other).unwrap();
    let homes = crate::account::home::Homes::at(directory.path().join("homes"));
    let store = crate::account::registry::Store::at(directory.path().join("accounts"));
    let reservation = super::super::super::account_lifecycle::Reservation::test_install(
        &host,
        &[crate::account::Account::linked(
            Provider::Claude,
            uuid::Uuid::new_v4(),
            other,
        )],
        store,
        &homes,
    )
    .unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    let mut watcher = unsafe { std::fs::File::from_raw_fd(fd) };
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    assert!(
        unsafe {
            libc::inotify_add_watch(
                watcher.as_raw_fd(),
                cpath.as_ptr(),
                libc::IN_OPEN | libc::IN_ACCESS,
            )
        } >= 0
    );
    assert!(inspect(&host, source.id).is_err());
    let request = ClientRequest::ChatReleaseInspect { chat_id: source.id };
    assert!(super::super::super::account_lifecycle::admit(&host, &request).is_err());
    let mut events = [0_u8; 256];
    assert_eq!(
        watcher.read(&mut events).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(reservation);
    assert_eq!(inspect(&host, source.id).unwrap().release_blocked, None);
}

#[test]
fn history_release_reservation_prevents_a_new_attached_view() {
    let host = host();
    let (_directory, source, _) = closed_history(&host);
    let inspection = inspect(&host, source.id).unwrap();
    let gate = host.lock().unwrap().control_gate.clone();
    let release = {
        let _exclusive = gate.try_exclusive().unwrap();
        PendingRelease::reserve(&host, &inspection).unwrap()
    };
    let _io = gate.terminal_io();
    assert!(super::super::chat_list_inventory(&host.lock().unwrap()).is_empty());
    assert!(
        process_inner(
            &host,
            9,
            ClientRequest::ChatAttach {
                session: source.clone()
            }
        )
        .is_err()
    );
    assert!(
        host.lock().unwrap().chats[&source.id]
            .stream()
            .subscribers
            .is_empty()
    );
    drop(release);
    assert!(matches!(
        process_inner(
            &host,
            9,
            ClientRequest::ChatAttach {
                session: source.clone()
            }
        )
        .unwrap(),
        ServerResponse::ChatAttached { .. }
    ));
    assert!(
        host.lock().unwrap().chats[&source.id]
            .stream()
            .subscribers
            .contains_key(&9)
    );
}

#[test]
fn settling_a_transition_rechecks_an_unsubscribed_reader() {
    let host = host();
    let (_directory, source, _) = closed_history(&host);
    let (signal, pending) = std::sync::mpsc::sync_channel(1);
    host.history_retirement().set(Some(signal));
    {
        let mut state = host.lock().unwrap();
        state
            .chats
            .get_mut(&source.id)
            .unwrap()
            .stream()
            .subscribers
            .insert(2, false);
    }
    let transition = Reservation::for_history(&host, &source).unwrap().unwrap();
    process_inner(&host, 2, ClientRequest::ChatDetach { chat_id: source.id }).unwrap();
    pending.try_recv().unwrap();
    assert!(inspect(&host, source.id).unwrap().release_blocked.is_some());
    drop(transition);
    pending.try_recv().unwrap();
    let inspection = inspect(&host, source.id).unwrap();
    let release = PendingRelease::reserve(&host, &inspection).unwrap();
    drop(release);
    assert_eq!(
        pending.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
}
#[test]
fn unavailable_managed_registry_preserves_reader_until_verified_empty_registry_returns() {
    let host = host();
    let (_directory, source, handle) = history_reader(&host, false);
    let proof = inspect(&host, source.id).unwrap().proof;
    let verified_registry = host.services().take_execution_registry().unwrap();
    let blocked = inspect(&host, source.id).unwrap().release_blocked.unwrap();
    assert!(blocked.contains("registry is unavailable"), "{blocked}");
    assert!(release(&host, &proof, false).is_err());
    assert!(
        !handle.is_completed(),
        "unknown ownership must not even stop paging"
    );
    assert!(
        host.lock().unwrap().chats[&source.id]
            .handle()
            .same_actor(&handle)
    );
    assert!(
        verified_registry
            .lock()
            .unwrap()
            .retained_agent_sources(source.id)
            .unwrap()
            .is_empty()
    );
    host.services()
        .set_execution_registry(Some(verified_registry));
    let fresh = inspect(&host, source.id).unwrap();
    assert_eq!(fresh.release_blocked, None);
    release(&host, &fresh.proof, false).unwrap();
    assert!(handle.is_completed());
    assert!(!host.lock().unwrap().chats.contains_key(&source.id));
}

fn restore_client(
    host: &SharedHost,
    source: Session,
    client_id: ClientId,
) -> (
    Result<chat::client::ClientHandle, chat::StartFailure>,
    std::thread::JoinHandle<()>,
) {
    let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, client_id, server_host);
    });
    (
        chat::client::ClientHandle::fixture_restore(client, source),
        server,
    )
}

#[test]
fn pending_terminal_handoff_can_reattach_and_complete_without_starting_a_writer() {
    use crate::{
        control::ControlClient,
        host::model::Registry,
        model::{CardId, CardKind},
        terminal::RenderStreamFixture,
        workspace_model::{
            ModelEdit,
            views::{Change, Pane, Scope},
        },
    };

    let directory = crate::fixture_tempdir().unwrap();
    let host = host();
    let mut source = session();
    source.launch.recipe.working_directory = directory.path().into();
    source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    let proof = host.lock().unwrap().proof().clone();
    source.proof = Some(proof.clone());
    source.launch.recipe.program = "claude".into();
    let recipe = source.launch.terminal_recipe().unwrap();
    // A committed handoff retains the descriptor published by the daemon,
    // including its ownership proof, even after the replacement retires.
    let terminal = crate::model::TerminalSession {
        id: TerminalId::new(),
        launch: recipe,
        continuity: crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        resume_hint: None,
        transcript_path: Some("/private/transcript".into()),
    };
    source.terminal = Some(Box::new(crate::model::TerminalSession {
        id: source.id,
        launch: source.launch.recipe.clone(),
        ..terminal.clone()
    }));
    let mut registry = Registry::at(&directory.path().join("workspace.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: directory.path().into(),
            name: "Fixture".into(),
            kind: Default::default(),
        })
        .unwrap();
    let scope = Scope::Worktree {
        repository: directory.path().into(),
        path: directory.path().into(),
    };
    let pane = Pane {
        id: CardId::new(),
        title: "Original chat".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: None,
        kind: CardKind::Chat(source.clone()),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![pane.clone()],
            closed: vec![],
        })
        .unwrap();
    let receipt = TerminalHandoff {
        pane: registry.chat_handoff_pane(source.id).unwrap(),
        ..TerminalHandoff::new(
            source.clone(),
            terminal.clone(),
            1,
            BTreeMap::new(),
            Instant::now() + Duration::from_secs(30),
        )
    };
    assert_eq!(receipt.pane, Some(pane.id));
    let registry = Arc::new(std::sync::Mutex::new(registry));
    {
        let mut state = host.lock().unwrap();
        state
            .services
            .set_execution_registry(Some(registry.clone()));
        state.chat_handoffs.insert(source.id, receipt);
    }
    let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, 63, server_host);
    });
    let refused = match chat::client::ClientHandle::fixture_start_on(client, source.clone(), |_| {})
    {
        Err(failure) => failure,
        Ok(_) => panic!("a committed handoff cannot start a second native writer"),
    };
    server.join().unwrap();
    assert_eq!(
        refused.recovery,
        chat::Recovery::Retry,
        "{}",
        refused.message
    );
    let mut changed = source.clone();
    changed
        .launch
        .recipe
        .arguments
        .push("--another-recipe".into());
    assert!(!Reservation::new(&host, &changed).err().unwrap().retryable);
    let (restored, server) = restore_client(&host, source.clone(), 64);
    let restored = restored.unwrap();
    assert_eq!(restored.session(), source);
    assert_eq!(restored.return_terminal().unwrap(), terminal);
    drop(restored);
    server.join().unwrap();
    // The persist worker uses a fresh, unattached connection after restart.
    let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, 65, server_host);
    });
    let mut client = ControlClient::from_stream(client).unwrap();
    let verify = |client: &mut ControlClient, card, source, terminal| {
        client.request_strict(ClientRequest::VerifyChatTerminalHandoff {
            card,
            source,
            terminal,
        })
    };
    let mut projected = terminal.clone();
    projected.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe: projected.launch.clone(),
        last_exit: None,
    };
    assert!(matches!(
        verify(&mut client, pane.id, source.id, projected.clone()).unwrap(),
        ServerResponse::Accepted
    ));
    assert!(verify(&mut client, CardId::new(), source.id, projected.clone()).is_err());
    assert!(verify(&mut client, pane.id, TerminalId::new(), projected.clone()).is_err());
    let mut unrelated = projected.clone();
    unrelated.id = TerminalId::new();
    assert!(verify(&mut client, pane.id, source.id, unrelated).is_err());
    let mut wrong_recipe = projected.clone();
    wrong_recipe.launch.arguments.push("--other-recipe".into());
    assert!(verify(&mut client, pane.id, source.id, wrong_recipe).is_err());
    let mut wrong_path = projected.clone();
    wrong_path.transcript_path = Some("/unrelated/transcript".into());
    assert!(verify(&mut client, pane.id, source.id, wrong_path).is_err());

    let stream = RenderStreamFixture::new(|_| {});
    {
        let mut state = host.lock().unwrap();
        assert!(state.chats.is_empty());
        assert!(state.chat_spawning.is_empty());
        assert!(state.native_actor_startups.is_empty());
        assert!(state.terminals.is_empty());
        assert_eq!(state.chat_handoffs[&source.id].source, source);
        let origin = state.chat_handoffs[&source.id].terminal_origin();
        state.reserve_spawn(terminal.id).unwrap();
        state
            .finish_spawn(65, terminal.clone(), stream.handle.clone(), false)
            .unwrap();
        state.terminals.get_mut(&terminal.id).unwrap().chat_handoff = origin;
    }
    let published = Pane {
        kind: CardKind::Terminal(terminal.clone()),
        ..pane.clone()
    };
    let edit = |change| {
        let mut registry = registry.lock().unwrap();
        let expected_revision = registry.view_revision(&scope).unwrap();
        registry
            .apply(&ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision,
                operation: uuid::Uuid::new_v4(),
                change,
            })
            .unwrap();
    };
    edit(Change::Update {
        before: pane.clone(),
        pane: published,
    });
    client.commit_terminal_handoff(terminal.id).unwrap();
    assert!(!host.lock().unwrap().chat_handoffs.contains_key(&source.id));
    assert!(matches!(
        verify(&mut client, pane.id, source.id, projected.clone()).unwrap(),
        ServerResponse::Accepted
    ));
    edit(Change::Remove { id: pane.id });
    assert!(verify(&mut client, pane.id, source.id, projected).is_err());
    drop(client);
    server.join().unwrap();
}

#[test]
fn pending_inventory_proves_the_daemon_without_replacing_its_reservation() {
    let host = host();
    let mut source = session();
    source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    assert_eq!(source.proof, None);
    let reservation = Reservation::new(&host, &source).unwrap().unwrap();
    let ServerResponse::ChatListed { sessions } =
        process_inner(&host, 61, ClientRequest::ChatList).unwrap()
    else {
        panic!("pending inventory response")
    };
    let mut expected = source.clone();
    expected.proof = Some(host.lock().unwrap().proof().clone());
    assert_eq!(sessions, vec![expected]);
    assert_eq!(
        host.lock().unwrap().chat_spawning.get(&source.id),
        Some(&source)
    );
    drop(reservation);
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert!(host.lock().unwrap().chats.is_empty());
}

#[test]
fn proofless_client_restore_of_a_pending_start_reports_transition_not_identity_mismatch() {
    let host = host();
    let mut source = session();
    source.launch.session_id = Some("12345678-1234-4234-8234-123456789abc".into());
    assert_eq!(source.proof, None);
    let reservation = Reservation::new(&host, &source).unwrap().unwrap();
    // This is the real client handshake, inventory lookup and attach over
    // the actual daemon request dispatcher, not a direct ChatStart call.
    let (result, server) = restore_client(&host, source.clone(), 62);
    let failure = match result {
        Err(failure) => failure,
        Ok(_) => panic!("a pending provider start must not be replaced"),
    };
    server.join().unwrap();
    assert_eq!(failure.recovery, chat::Recovery::Retry);
    // What a window goes by to ask for the chat again.
    assert!(failure.is_ownership_changing(), "{failure:?}");
    assert_eq!(
        host.lock().unwrap().chat_spawning.get(&source.id),
        Some(&source)
    );
    assert!(host.lock().unwrap().chats.is_empty());
    drop(reservation);
    assert!(host.lock().unwrap().chat_spawning.is_empty());
}

fn wait_for_client_history(client: &chat::client::ClientHandle, read_only: bool) {
    client.set_visible(true).unwrap();
    crate::test_timing::wait_for("the real client to receive saved history", || {
        let snapshot = client.snapshot();
        // A reader's single initial frame applies its history, read-only
        // reason and exit one event at a time, so a view can attach between
        // them. Release requires the settled reader, so wait for its exit.
        ((!read_only || (snapshot.read_only_reason.is_some() && snapshot.exited))
            && snapshot.items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))))
        .then_some(())
    });
}

#[test]
fn explicit_history_opens_read_only_when_its_checkout_returns() {
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};

    let host = host();
    let (fixture, mut source, _) = history_reader(&host, true);
    host.lock().unwrap().chats.remove(&source.id);
    source.id = TerminalId::new();
    source.proof = None;
    let marker = fixture.path().join("provider-started");
    let program = fixture.path().join("provider");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf started > '{}'\nexit 91\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    source.launch.recipe.program = program.to_str().unwrap().into();

    assert!(!source.launch.recipe.working_directory.exists());
    let (client, server) = UnixStream::pair().unwrap();
    let selected = source.clone();
    let requester = thread::spawn(move || {
        chat::client::ClientHandle::fixture_connect(
            client,
            selected,
            chat::Intent::OpenHistory,
            None,
        )
    });
    std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, 71, server_host);
    });
    let first = requester.join().unwrap().unwrap();
    wait_for_client_history(&first, true);
    let execution = host.lock().unwrap().chats[&source.id].execution_instance();

    let (client, retry_server) = UnixStream::pair().unwrap();
    let server_host = host.clone();
    let retry_server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(retry_server, 72, server_host);
    });
    let retry = chat::client::ClientHandle::fixture_connect(
        client,
        source.clone(),
        chat::Intent::OpenHistory,
        None,
    )
    .unwrap();
    assert_eq!(first.session(), retry.session());
    assert_eq!(
        host.lock().unwrap().chats[&source.id].execution_instance(),
        execution
    );
    assert!(!marker.exists());
    drop(retry);
    drop(first);
    retry_server.join().unwrap();
    server.join().unwrap();
}

#[test]
fn explicit_history_reattaches_the_exact_saved_reader_after_daemon_restart() {
    use std::os::unix::net::UnixStream;

    let previous = host();
    let (fixture, source, _) = history_reader(&previous, false);
    let registry = previous.services().execution_registry();
    let connect = |host: &SharedHost, client_id, session: Session| {
        let (client, server) = UnixStream::pair().unwrap();
        let host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve_fixture_user(server, client_id, host);
        });
        let result = chat::client::ClientHandle::fixture_connect(
            client,
            session,
            chat::Intent::OpenHistory,
            None,
        );
        (result, server)
    };
    let (first, server) = connect(&previous, 71, source.clone());
    let first = first.unwrap();
    wait_for_client_history(&first, true);
    let saved = first.session();
    assert_eq!(saved, source);
    drop(first);
    server.join().unwrap();
    drop(previous);

    std::fs::create_dir(&saved.launch.recipe.working_directory).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("restarted-capacity-test"),
        boot_id: BootId::new("new-boot"),
        host_incarnation: HostIncarnation::new("new-incarnation"),
    };
    let state = HostState::new(proof.clone());
    state.services.set_execution_registry(registry);
    let current = Arc::new(HostLock::new(state));
    let (restored, restored_server) = connect(&current, 72, saved.clone());
    let restored = restored.unwrap();
    wait_for_client_history(&restored, true);
    let mut expected = saved.clone();
    expected.proof = Some(proof);
    assert_eq!(restored.session(), expected);
    let execution = current.lock().unwrap().chats[&saved.id].execution_instance();

    let mut other_account = saved.clone();
    other_account.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        fixture
            .path()
            .join("another-account")
            .to_str()
            .unwrap()
            .into(),
    );
    let (wrong, wrong_server) = connect(&current, 73, other_account);
    assert!(
        wrong.is_err(),
        "the old proof must not bypass exact matching"
    );
    wrong_server.join().unwrap();

    let (retry, retry_server) = connect(&current, 74, saved.clone());
    let retry = retry.unwrap();
    assert_eq!(retry.session(), expected);
    let state = current.lock().unwrap();
    assert_eq!(state.chats[&saved.id].execution_instance(), execution);
    assert!(!state.chats[&saved.id].handle().owns_work());
    drop(state);
    drop(retry);
    drop(restored);
    retry_server.join().unwrap();
    restored_server.join().unwrap();
}

#[test]
fn explicit_history_with_a_distinct_id_reads_while_the_writer_stays_live() {
    use std::os::unix::net::UnixStream;

    let host = host();
    let (_directory, source, writer) = live_history_writer(&host);
    assert!(writer.owns_work());
    assert!(!source.launch.recipe.working_directory.exists());

    let mut reader = source.clone();
    reader.id = TerminalId::new();
    reader.proof = None;
    assert!(
        Reservation::new(&host, &reader).is_err(),
        "a second writer is still refused"
    );
    let (client, server) = UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, 74, server_host);
    });
    let id = reader.id;
    let reader = chat::client::ClientHandle::fixture_connect(
        client,
        reader,
        chat::Intent::OpenHistory,
        None,
    )
    .unwrap();
    wait_for_client_history(&reader, true);
    {
        let state = host.lock().unwrap();
        assert!(state.chats[&source.id].handle().owns_work());
        assert!(!state.chats[&id].handle().owns_work());
        assert_eq!(usage(&state), 1);
    }
    drop(reader);
    server.join().unwrap();
    writer.close().unwrap();
}

#[test]
fn explicit_history_reads_a_saved_codex_conversation_without_its_app_server() {
    use std::os::unix::net::UnixStream;

    let host = host();
    let directory = crate::fixture_tempdir().unwrap();
    let registry =
        super::super::super::model::Registry::at(&directory.path().join("capacity-model.sqlite"))
            .unwrap();
    host.services()
        .set_execution_registry(Some(Arc::new(std::sync::Mutex::new(registry))));
    let conversation = "12345678-1234-4234-8234-123456789abc";
    let saved = directory.path().join("codex/sessions/2026/12/10");
    std::fs::create_dir_all(&saved).unwrap();
    let records = [
        serde_json::json!({"type":"session_meta","payload":{"id":conversation}}),
        serde_json::json!({"type":"response_item","payload":{
            "type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"durable history body"}]
        }}),
    ];
    std::fs::write(
        saved.join(format!("rollout-2026-12-10T00-00-00-{conversation}.jsonl")),
        records.map(|record| record.to_string()).join("\n") + "\n",
    )
    .unwrap();
    let mut reader = session();
    reader.launch.provider = crate::agent::Provider::Codex;
    reader.launch.session_id = Some(conversation.into());
    // Nothing can be started from here: neither the program nor the checkout
    // exists.
    reader.launch.recipe.program = directory.path().join("no-codex").to_str().unwrap().into();
    reader.launch.recipe.working_directory = directory.path().join("missing-project");
    reader
        .launch
        .recipe
        .environment
        .insert("HOME".into(), directory.path().to_str().unwrap().into());
    reader.launch.recipe.environment.insert(
        "CODEX_HOME".into(),
        directory.path().join("codex").to_str().unwrap().into(),
    );
    let id = reader.id;
    let (client, server) = UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || {
        super::super::super::client::serve_fixture_user(server, 74, server_host);
    });
    let reader = chat::client::ClientHandle::fixture_connect(
        client,
        reader,
        chat::Intent::OpenHistory,
        None,
    )
    .unwrap();
    wait_for_client_history(&reader, true);
    {
        let state = host.lock().unwrap();
        assert!(!state.chats[&id].handle().owns_work());
        assert_eq!(usage(&state), 0);
    }
    drop(reader);
    server.join().unwrap();
}

#[test]
fn explicit_history_does_not_send_a_start_to_a_legacy_daemon() {
    use crate::terminal_ipc::{
        ClientEnvelope, PROTOCOL_VERSION, ServerEnvelope, ServerMessage, read_frame, write_frame,
    };
    use std::{io::Read, os::unix::net::UnixStream, time::Duration};

    let host = host();
    let (_fixture, mut source, _) = history_reader(&host, true);
    source.proof = None;
    let proof = host.lock().unwrap().proof().clone();
    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let legacy = thread::spawn(move || {
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).unwrap(), 0);
    });

    let failure = chat::client::ClientHandle::fixture_connect(
        client,
        source,
        chat::Intent::OpenHistory,
        None,
    )
    .err()
    .unwrap();
    assert!(
        failure
            .message
            .contains("open this saved conversation read-only")
    );
    legacy.join().unwrap();
}

#[test]
fn released_history_reopens_through_real_client_restore_even_when_directory_returns() {
    use std::os::unix::fs::PermissionsExt;
    for (writer, directory_returns) in [(false, false), (false, true), (true, false), (true, true)]
    {
        let host = host();
        let (directory, mut source, _) = if writer {
            let result = completed_writer(&host);
            std::fs::remove_dir(&result.1.launch.recipe.working_directory).unwrap();
            result
        } else {
            history_reader(&host, false)
        };
        let marker = directory.path().join("provider-started");
        let program = if writer {
            std::path::PathBuf::from(&source.launch.recipe.program)
        } else {
            directory.path().join("provider")
        };
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\nprintf started > '{}'\nexit 91\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        source.launch.recipe.program = program.to_string_lossy().into_owned();
        host.lock()
            .unwrap()
            .chats
            .get_mut(&source.id)
            .unwrap()
            .set_session_for_test(source.clone());
        let (first, server) = restore_client(&host, source.clone(), 41);
        let first = first.unwrap();
        wait_for_client_history(&first, !writer);
        assert_eq!(first.session(), source);
        assert!(first.snapshot().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
        drop(first);
        server.join().unwrap();
        assert!(
            host.lock().unwrap().chats[&source.id]
                .stream()
                .subscribers
                .is_empty()
        );

        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server =
            thread::spawn(move || super::super::super::client::serve(server, 42, server_host));
        let mut control = crate::control::ControlClient::from_stream(client).unwrap();
        control.authenticate(Default::default()).unwrap();
        let ServerResponse::ChatReleaseInspected { inspection } = control
            .fixture_request(ClientRequest::ChatReleaseInspect { chat_id: source.id })
            .unwrap()
        else {
            panic!("release inspection response")
        };
        assert_eq!(inspection.release_blocked, None);
        assert!(matches!(
            control
                .fixture_request(ClientRequest::ChatRelease {
                    proof: inspection.proof,
                    dry_run: false
                })
                .unwrap(),
            ServerResponse::ChatReleased { dry_run: false, .. }
        ));
        drop(control);
        server.join().unwrap();
        assert!(!host.lock().unwrap().chats.contains_key(&source.id));
        if directory_returns {
            std::fs::create_dir(&source.launch.recipe.working_directory).unwrap();
        }

        let pending = session();
        {
            let mut state = host.lock().unwrap();
            state.native_chat_capacity = 1;
            state.chat_spawning.insert(pending.id, pending.clone());
        }
        // A full daemon still shows saved history: the reader runs no
        // provider and holds no slot.
        let (restored, server) = restore_client(&host, source.clone(), 44);
        let restored = restored.unwrap();
        wait_for_client_history(&restored, true);
        assert_eq!(usage(&host.lock().unwrap()), 1);
        host.lock().unwrap().chat_spawning.remove(&pending.id);
        assert_eq!(restored.session(), source);
        assert!(restored.snapshot().read_only_reason.is_some());
        assert!(restored.snapshot().items.iter().any(|item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text.contains("durable history body"))));
        assert!(
            !marker.exists(),
            "restoring history must never execute the provider program"
        );
        assert!(
            host.lock().unwrap().chats[&source.id]
                .handle()
                .is_read_only_history()
        );
        assert!(!host.lock().unwrap().chats[&source.id].handle().owns_work());
        // Explicit continuation uses the exact currently authenticated
        // reader descriptor, not a fabricated retirement or new source.
        let ServerResponse::ChatResumePrepared { session: prepared } = process_inner(
            &host,
            0,
            ClientRequest::ChatPrepareResume {
                source: source.clone(),
            },
        )
        .unwrap() else {
            panic!("exact history preparation expected")
        };
        assert_eq!(prepared, source);
        let mut changed = source.clone();
        changed.launch.recipe.working_directory = directory.path().join("another-project");
        assert!(
            process_inner(
                &host,
                0,
                ClientRequest::ChatPrepareResume { source: changed }
            )
            .is_err()
        );
        host.lock()
            .unwrap()
            .chat_spawning
            .insert(source.id, source.clone());
        assert!(
            process_inner(
                &host,
                0,
                ClientRequest::ChatPrepareResume {
                    source: source.clone()
                }
            )
            .is_err()
        );
        host.lock().unwrap().chat_spawning.remove(&source.id);
        assert!(
            !marker.exists(),
            "preparation must never execute the provider"
        );
        drop(restored);
        server.join().unwrap();
        // Join the owned reader before dropping its host; a final callback
        // must not become the last host owner and drop its own worker.
        let reader = host
            .lock()
            .unwrap()
            .chats
            .remove(&source.id)
            .unwrap()
            .handle();
        reader.close().unwrap();
    }
}

#[test]
fn saved_history_preparation_retries_pending_transitions_without_changing_identity() {
    for pending in 0..4 {
        let host = host();
        let (directory, source, handle) = history_reader(&host, false);
        let (client, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let server = thread::spawn(move || {
            super::super::super::client::serve(server, 81, server_host);
        });
        let mut control = crate::control::ControlClient::from_stream(client).unwrap();
        control.authenticate(Default::default()).unwrap();
        {
            let mut state = host.lock().unwrap();
            match pending {
                0 => state.set_shutting_down(true),
                1 => {
                    state.chat_spawning.insert(source.id, source.clone());
                }
                2 => {
                    state.native_actor_startups.insert(
                        source.id,
                        retained_actor::Startup {
                            local: false,
                            owned_codex: None,
                            source: source.clone(),
                            requested: source.clone(),
                            failed_close: None,
                            context: Arc::new(
                                chat::protocol::ExecutionContext::capture(directory.path())
                                    .unwrap(),
                            ),
                        },
                    );
                }
                3 => state
                    .chats
                    .get_mut(&source.id)
                    .unwrap()
                    .set_returning_terminal(true),
                _ => unreachable!(),
            }
        }
        let refused = control
            .fixture_request(ClientRequest::ChatPrepareResume {
                source: source.clone(),
            })
            .unwrap_err();
        let mut changed = source.clone();
        changed
            .launch
            .recipe
            .arguments
            .push("--different-recipe".into());
        {
            let mut state = host.lock().unwrap();
            state.set_shutting_down(false);
            state.chat_spawning.remove(&source.id);
            state.native_actor_startups.remove(&source.id);
            state
                .chats
                .get_mut(&source.id)
                .unwrap()
                .set_returning_terminal(false);
        }
        // The global shutdown gate may refuse before examining identity.
        // Once admission reopens, a different recipe remains permanent.
        let conflict = control
            .fixture_request(ClientRequest::ChatPrepareResume { source: changed })
            .unwrap_err();
        let prepared = control
            .fixture_request(ClientRequest::ChatPrepareResume {
                source: source.clone(),
            })
            .unwrap();
        let same_actor = host.lock().unwrap().chats[&source.id]
            .handle()
            .same_actor(&handle);
        drop(control);
        server.join().unwrap();
        handle.close().unwrap();
        assert!(
            matches!(
                refused,
                crate::control::ControlError::Remote {
                    retryable: true,
                    ..
                }
            ),
            "pending case {pending}: {refused}"
        );
        assert!(
            matches!(
                conflict,
                crate::control::ControlError::Remote {
                    retryable: false,
                    ..
                }
            ),
            "descriptor conflict in case {pending}: {conflict}"
        );
        assert!(
            matches!(prepared, ServerResponse::ChatResumePrepared { session } if session == source)
        );
        assert!(
            same_actor,
            "preparation must keep the original paging actor"
        );
    }
}

#[test]
fn missing_saved_history_retries_unknown_ownership_but_blocks_managed_and_native_sources() {
    let host = host();
    let (_directory, source, _) = closed_history(&host);
    let proof = inspect(&host, source.id).unwrap().proof;
    release(&host, &proof, false).unwrap();
    let registry = host.services().take_execution_registry().unwrap();
    let (missing, server) = restore_client(&host, source.clone(), 51);
    let missing = match missing {
        Err(failure) => failure,
        Ok(_) => panic!("an unreadable owner registry must not admit history"),
    };
    server.join().unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    host.services()
        .set_execution_registry(Some(registry.clone()));
    let (repaired, server) = restore_client(&host, source.clone(), 52);
    let repaired = repaired.unwrap();
    wait_for_client_history(&repaired, true);
    let same_source = repaired.session() == source;
    drop(repaired);
    server.join().unwrap();
    let proof = inspect(&host, source.id).unwrap().proof;
    release(&host, &proof, false).unwrap();
    registry
        .lock()
        .unwrap()
        .register_agent_authority(&crate::agent_execution::HostedSession::Chat(source.clone()))
        .unwrap();
    let (managed, server) = restore_client(&host, source.clone(), 53);
    let managed = match managed {
        Err(failure) => failure,
        Ok(_) => panic!("managed history requires its owned-agent route"),
    };
    server.join().unwrap();
    registry
        .lock()
        .unwrap()
        .retire_agent_authority(&crate::agent_execution::HostedSession::Chat(source.clone()))
        .unwrap();
    let mut durable = source.clone();
    durable.native_continuity = chat::NativeContinuity::Durable {
        provider_version: "test".into(),
    };
    let native =
        process_inner(&host, 51, ClientRequest::ChatAttach { session: durable }).unwrap_err();
    let mut wrong_daemon = source;
    wrong_daemon.proof = None;
    let proof = process_inner(
        &host,
        51,
        ClientRequest::ChatAttach {
            session: wrong_daemon,
        },
    )
    .unwrap_err();
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(host.lock().unwrap().chat_spawning.is_empty());
    assert_eq!(
        missing.recovery,
        chat::Recovery::Retry,
        "{}",
        missing.message
    );
    assert!(same_source);
    assert_eq!(
        managed.recovery,
        chat::Recovery::Blocked,
        "{}",
        managed.message
    );
    assert!(!native.retryable);
    assert!(!proof.retryable);
}

#[test]
fn old_epoch_history_recovery_uses_real_handshake_without_launching_65_providers() {
    use std::os::unix::fs::PermissionsExt;
    let started = Instant::now();
    let host = host();
    let (directory, template, _) = closed_history(&host);
    let original = inspect(&host, template.id).unwrap();
    release(&host, &original.proof, false).unwrap();
    let program = directory.path().join("must-not-run-provider");
    let marker = directory.path().join("provider-was-started");
    std::fs::write(
        &program,
        format!("#!/bin/sh\ntouch '{}'\nexit 91\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    for index in 0..65 {
        // Half the run exercises a restored cwd. Neither filesystem state
        // may select the provider constructor instead of forced History.
        if index == 32 {
            std::fs::create_dir(&template.launch.recipe.working_directory).unwrap();
        }
        let mut source = template.clone();
        source.id = TerminalId::new();
        source.launch.recipe.program = program.to_string_lossy().into_owned();
        source.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        source.proof.as_mut().unwrap().host_incarnation = HostIncarnation::new("previous-daemon");
        let transcript = provider_history_path(&source);
        std::fs::write(&transcript, serde_json::json!({"type":"user","uuid":format!("item-{index}"),"parentUuid":null,"sessionId":source.launch.session_id,"message":{"role":"user","content":"durable history body"}}).to_string()+"\n").unwrap();
        let (client, server) = restore_client(&host, source.clone(), 100 + index);
        let client = client.unwrap();
        wait_for_client_history(&client, true);
        let mut expected = source.clone();
        expected.proof = Some(host.lock().unwrap().proof().clone());
        assert_eq!(client.session(), expected);
        let witness = client
            .authenticated_upgrade_recovery()
            .expect("actual Resolve/Attach witness");
        assert!(witness.validate());
        assert_eq!(witness.source(), &source);
        assert_eq!(witness.replacement(), &expected);
        {
            let state = host.lock().unwrap();
            let reader = &state.chats[&source.id];
            assert!(reader.handle().is_read_only_history());
            assert!(!reader.handle().owns_work());
            assert!(!reader.stream().subscribers.contains_key(&0));
            assert!(!reader.stream().observations.contains_key(&0));
        }
        assert!(!marker.exists(), "automatic restore launched a provider");
        if index == 0 {
            let mut older_alias = source.clone();
            older_alias.proof.as_mut().unwrap().host_incarnation =
                HostIncarnation::new("still-older-window");
            let (second, second_server) = restore_client(&host, older_alias.clone(), 301);
            let second = second.unwrap();
            wait_for_client_history(&second, true);
            assert_eq!(second.session(), expected);
            let second_witness = second.authenticated_upgrade_recovery().unwrap();
            assert!(second_witness.validate());
            assert_eq!(second_witness.source(), &older_alias);
            let mut changed_account = older_alias.clone();
            changed_account
                .launch
                .recipe
                .environment
                .insert("CLAUDE_CONFIG_DIR".into(), "/different-account".into());
            assert!(register_saved_history_alias(&host, &changed_account).is_err());
            drop(second);
            second_server.join().unwrap();
        }
        drop(client);
        server.join().unwrap();
        let release_proof = inspect(&host, source.id).unwrap();
        assert_eq!(release_proof.release_blocked, None);
        release(&host, &release_proof.proof, false).unwrap();
    }
    assert!(host.lock().unwrap().chats.is_empty());
    assert!(!marker.exists());
    eprintln!(
        "65 exact history handshakes and releases: {:?}",
        started.elapsed()
    );
}

#[test]
fn history_preview_preserves_an_attached_view_and_unrelated_live_consent() {
    struct Idle;
    impl chat::protocol::Adapter for Idle {
        fn initialize(&mut self) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<chat::protocol::Step, String> {
            Ok(Default::default())
        }
    }
    let host = host();
    let (directory, source, _) = history_reader(&host, false);
    let (view, server) = restore_client(&host, source.clone(), 71);
    let view = view.unwrap();
    wait_for_client_history(&view, true);
    // A genuine fixture-owned pipe process supplies unrelated live work.
    let mut live = session();
    live.proof = Some(host.lock().unwrap().proof().clone());
    live.launch.recipe.program = "/bin/cat".into();
    live.launch.recipe.working_directory = directory.path().to_path_buf();
    let spec = chat::protocol::ProcessSpec::from(&live.launch.recipe);
    let mut initial = chat::protocol::Step::default();
    let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
    let handle = Handle::start(spec, Box::new(Idle), initial, store, None, |_| {}).unwrap();
    host.lock().unwrap().chats.insert(live.id, {
        let __exec_instance = uuid::Uuid::new_v4();
        let __session = live.clone();
        let __handle = handle.clone();
        let __stream = crate::host::chat::presentation::ChatStream::shared(
            __handle.clone(),
            __exec_instance,
            &__session,
            BTreeMap::new(),
            BTreeMap::new(),
        );
        Record {
            console_recipe: None,
            paired_terminal: None,
            source_process: None,
            completion_observed: false,
            stream: __stream,
        }
    });
    let preview = |client_id| {
        let (stream, socket) = std::os::unix::net::UnixStream::pair().unwrap();
        let server_host = host.clone();
        let worker = thread::spawn(move || {
            super::super::super::client::serve(socket, client_id, server_host)
        });
        let proof = host.lock().unwrap().proof().clone();
        crate::host::upgrade_inspect::InspectionClient::fixture_inspect_history(
            stream, &source, proof,
        )
        .unwrap();
        worker.join().unwrap();
    };
    preview(72);
    let generation = host.lock().unwrap().inventory_generation;
    let before = host
        .lock()
        .unwrap()
        .upgrade_impact(crate::update::impact::Policy::WhenIdle)
        .unwrap();
    assert!(before.sessions.iter().any(|session| session.id == live.id));
    preview(73);
    let after = host
        .lock()
        .unwrap()
        .upgrade_impact(crate::update::impact::Policy::WhenIdle)
        .unwrap();
    assert_eq!(host.lock().unwrap().inventory_generation, generation);
    assert!(before.preserves_consent(&after));
    assert!(!handle.is_completed());
    assert!(view.is_connected());
    assert_eq!(view.session(), source);
    assert!(
        host.lock().unwrap().chats[&source.id]
            .stream()
            .subscribers
            .contains_key(&71)
    );
    assert!(
        inspect(&host, source.id)
            .unwrap()
            .release_blocked
            .unwrap()
            .contains("attached")
    );
    drop(view);
    server.join().unwrap();
    handle.close().unwrap();
    host.lock().unwrap().chats.remove(&live.id);
    let inspection = inspect(&host, source.id).unwrap();
    release(&host, &inspection.proof, false).unwrap();
}

#[test]
fn outdated_background_tasks_check_allows_none_but_protects_nonzero() {
    assert!(background_tasks_clear(true, None));
    assert!(background_tasks_clear(true, Some(0)));
    assert!(!background_tasks_clear(true, Some(1)));
    assert!(!background_tasks_clear(false, None));
    assert!(background_tasks_clear(false, Some(0)));
    assert!(!background_tasks_clear(false, Some(1)));
}

#[test]
fn outdated_record_detection_handles_old_versions_and_unstamped_test_builds() {
    use crate::daemon::holder_registry::{BuildIdentity, Kind, Process, Record};
    let process = Process::read(std::process::id() as i32).unwrap();
    let mut record = Record {
        version: 4,
        build: Some(BuildIdentity::current(Kind::Native)),
        kind: Kind::Native,
        application: crate::instance::APPLICATION_ID.into(),
        boot: crate::daemon::read_boot_id().unwrap(),
        terminal: TerminalId::new(),
        holder: process.clone(),
        root: process,
    };
    assert!(!is_outdated_record(&record));
    record.build.as_mut().unwrap().version =
        format!("{}+local.abc1234", crate::build_version::PRODUCT);
    assert!(
        !is_outdated_record(&record),
        "same product version with local stamp matches unstamped test harness"
    );
    record.build.as_mut().unwrap().version = "0.2.9".into();
    assert!(is_outdated_record(&record));
    record.build = None;
    assert!(is_outdated_record(&record));
}

#[test]
fn history_preview_waits_for_a_cold_reader_to_announce_its_saved_frame() {
    use crate::host::upgrade_inspect::InspectionClient;
    let host = host();
    let (_directory, source, _) = history_reader(&host, false);
    // Release the resident reader, so inspection starts a cold one.
    let inspection = inspect(&host, source.id).unwrap();
    release(&host, &inspection.proof, false).unwrap();
    assert!(host.lock().unwrap().chats.is_empty());
    // Attach returns once the reader runs, before it applies its saved
    // frame. Hold it there past the 64 reads, 5 ms apart, that inspection
    // once allowed before leaving the pane out of cold history (#3058).
    let release_reader =
        chat::runtime::hold_history_reader(&source.launch.recipe.working_directory);
    let (stream, socket) = std::os::unix::net::UnixStream::pair().unwrap();
    let server_host = host.clone();
    let server = thread::spawn(move || super::super::super::client::serve(socket, 81, server_host));
    let proof = host.lock().unwrap().proof().clone();
    let previewed = source.clone();
    let started = Instant::now();
    let preview =
        thread::spawn(move || InspectionClient::fixture_inspect_history(stream, &previewed, proof));
    const POLLING_BUDGET: Duration = Duration::from_millis(64 * 5);
    crate::test_timing::wait_for(
        "inspection to wait past the polling budget for the held reader",
        || {
            (preview.is_finished()
                || (InspectionClient::fixture_awaited_change(source.id)
                    && started.elapsed() > POLLING_BUDGET))
                .then_some(())
        },
    );
    let reader = host.lock().unwrap().chats[&source.id].handle();
    let held = reader.snapshot(None).unwrap();
    assert!(
        !held.exited && held.read_only_reason.is_none(),
        "the held reader applied its saved frame before release"
    );
    drop(release_reader);
    preview.join().unwrap().unwrap();
    server.join().unwrap();
    let settled = reader.snapshot(None).unwrap();
    assert!(settled.exited && settled.read_only_reason.is_some());
    assert!(reader.is_read_only_history() && !reader.owns_work());
}
