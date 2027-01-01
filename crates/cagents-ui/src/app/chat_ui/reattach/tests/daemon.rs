//! What a window asks of a daemon that isn't there at first, over the
//! connection it really makes.

use super::*;
use crate::{
    agent::Provider,
    model::HostSessionProof,
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::{Capabilities, Capability},
        named::Frame,
        write_frame,
    },
};
use std::{
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::Command,
    thread::JoinHandle,
};

const ROOT: &str = "CAGENTS_TEST_REATTACH_DAEMON_ROOT";
const WAIT: Duration = Duration::from_secs(10);

/// Runs the test `name` of this module in a process with a home and a runtime
/// directory of its own. True in that process.
fn in_private_home(name: &str) -> bool {
    in_private_home_from(name, &std::env::current_exe().unwrap())
}

/// [`in_private_home`], running the test's program from `program`.
fn in_private_home_from(name: &str, program: &Path) -> bool {
    if std::env::var_os(ROOT).is_some() {
        return true;
    }
    let root = cagents::test_fixture::tempdir().unwrap();
    let child = Command::new(program)
        .args([
            "--exact",
            &format!("app::chat_ui::reattach::tests::daemon::{name}"),
            "--nocapture",
        ])
        .env_clear()
        .env(ROOT, root.path())
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && output.contains("1 passed"),
        "{output}{}",
        String::from_utf8_lossy(&child.stderr),
    );
    false
}

/// What a connection asked of the daemon for its chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    /// The chat the daemon runs under this very name.
    Attach,
    /// To join the chat if it runs, and nothing else.
    Join,
    /// Something that can lead to a start.
    Restore,
}

/// How the daemon answers whatever is asked of it.
#[derive(Clone, Copy)]
enum Answers {
    /// It lets the window in.
    Attached,
    Refuses(ProtocolErrorCode, &'static str),
}

fn socket() -> PathBuf {
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    assert!(socket.starts_with(PathBuf::from(std::env::var_os(ROOT).unwrap())));
    socket
}

/// A daemon that serves one connection, and what that asked.
fn daemon(proof: HostSessionProof, answers: Answers) -> JoinHandle<Vec<Asked>> {
    let socket = socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + WAIT;
        let mut peer = loop {
            match listener.accept() {
                Ok((peer, _)) => break peer,
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
                    assert!(Instant::now() < deadline, "the window did not connect");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        };
        // It is gone again once this connection ends.
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        serve(&mut peer, &proof, answers)
    })
}

fn serve(peer: &mut UnixStream, proof: &HostSessionProof, answers: Answers) -> Vec<Asked> {
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    let mut asked = Vec::new();
    while let Ok(Some(frame)) = codec.read_decoding(peer, Frame::<ClientEnvelope>::decode) {
        let (request_id, request) = match frame {
            Frame::Baseline(envelope) => (envelope.request_id, Some(envelope.request)),
            Frame::Named(envelope) => {
                assert_eq!(envelope.capability(), Some(Capability::ResolveExistingChat));
                (envelope.request_id, None)
            }
        };
        let message = match (request, answers) {
            (Some(ClientRequest::Connect { .. }), _) => {
                let welcome = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                };
                let offered = Capabilities::only(Capability::ResolveExistingChat);
                write_frame(peer, &offered.with_frame(welcome)).unwrap();
                continue;
            }
            (Some(ClientRequest::ChatAttach { session }), Answers::Attached) => {
                asked.push(Asked::Attach);
                let snapshot = Snapshot {
                    session_id: session.launch.session_id.clone(),
                    ready: true,
                    native_continuity: session.native_continuity.clone(),
                    ..Snapshot::default()
                };
                let response = ServerResponse::ChatAttached { session, snapshot };
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response { response },
                    },
                )
                .unwrap();
                // And it goes away with its connection.
                break;
            }
            (request, Answers::Refuses(code, message)) => {
                asked.push(match request {
                    None => Asked::Join,
                    Some(ClientRequest::ChatAttach { .. }) => Asked::Attach,
                    Some(_) => Asked::Restore,
                });
                ServerMessage::Error(ProtocolError::new(code, message, true))
            }
            (request, Answers::Attached) => panic!("asked for more than its chat: {request:?}"),
        };
        write_frame(
            peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request_id),
                proof: proof.clone(),
                message,
            },
        )
        .unwrap();
    }
    asked
}

fn proof(daemon: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: format!("{daemon}-host").into(),
        boot_id: format!("{daemon}-boot").into(),
        host_incarnation: format!("{daemon}-incarnation").into(),
    }
}

/// Makes the connection that `card`'s attempt asks for.
fn ask(app: &Cagents, card: CardId) -> Result<ClientHandle, chat::StartFailure> {
    let attempt = app.chat_ui.attempt(card).expect("an attempt is out");
    let (session, intent) = (attempt.session.clone(), attempt.intent);
    Cagents::connect_chat_actor(
        app.workspace_write_admission().expect("writable"),
        app.card_endpoint(card),
        session,
        intent,
        None,
        false,
        None,
        None,
        None,
        None,
        |_| {},
    )
}

/// Makes the connection that `card`'s attempt asks for and brings the pane its
/// answer. Returns what was asked for, and how it failed.
fn connect(app: &mut Cagents, card: CardId) -> (chat::Intent, Option<chat::StartFailure>) {
    let result = ask(app, card);
    let attempt = app.chat_ui.attempt(card).expect("an attempt is out");
    let (target, intent) = (attempt.target, attempt.intent);
    let failure = result.as_ref().err().cloned();
    answer_start(app, target, result.map(Arc::new));
    (intent, failure)
}

/// A chat saved in a window that is opened now, from a daemon that has gone.
fn restored(app: &mut Cagents, provider: Provider, last: &HostSessionProof) -> CardId {
    let card = live_chat_for_provider(app, provider, Some(THREAD));
    let mut session = chat_runtime(app, card).session.clone();
    session.launch.session_id = Some(THREAD.into());
    session.proof = Some(last.clone());
    if provider == Provider::Claude {
        session.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
            protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
    }
    app.chat_forget(card);
    app.cards.insert(card, CardRuntime::Loading);
    drop(app.open_chat(card, session, chat::Intent::Restore));
    card
}

fn daemon_goes_and_comes_back(app: &mut Cagents) {
    drop(app.update(Message::DaemonHealth(away())));
    drop(app.update(Message::DaemonHealth(Health::Responsive)));
}

/// A window opened before its daemon still owes each chat its restore. It is
/// made once a daemon is there to answer, and from then on the window only
/// joins what runs.
#[test]
fn a_window_opened_before_its_daemon_restores_its_chats_once() {
    if !in_private_home("a_window_opened_before_its_daemon_restores_its_chats_once") {
        return;
    }
    let mut app = test_app();
    let last = proof("last");
    let cards = [Provider::Claude, Provider::Antigravity, Provider::Codex]
        .map(|provider| restored(&mut app, provider, &last));
    for card in cards {
        let (intent, failure) = connect(&mut app, card);
        assert_eq!(intent, chat::Intent::Restore);
        let failure = failure.expect("no daemon runs");
        assert_eq!(failure.recovery, chat::Recovery::Unreached, "{failure:?}");
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected && runtime.rejoin.follows());
    }
    for card in cards {
        make_attempt(&mut app, card);
        let (intent, failure) = connect(&mut app, card);
        assert_eq!(intent, chat::Intent::Restore);
        assert_eq!(failure.unwrap().recovery, chat::Recovery::Unreached);
    }

    daemon_goes_and_comes_back(&mut app);
    let refuses = Answers::Refuses(
        ProtocolErrorCode::TerminalUnavailable,
        chat::OWNERSHIP_CHANGING,
    );
    for card in cards {
        let server = daemon(proof("next"), refuses);
        let (intent, failure) = connect(&mut app, card);
        assert_eq!(intent, chat::Intent::Restore);
        assert_eq!(failure.unwrap().recovery, chat::Recovery::Retry);
        assert!(server.join().unwrap().contains(&Asked::Restore));
    }
    for round in 0..3 {
        if round == 2 {
            daemon_goes_and_comes_back(&mut app);
        }
        for card in cards {
            if round != 2 {
                make_attempt(&mut app, card);
            }
            // Round 1 finds the daemon away again.
            let server = (round != 1).then(|| daemon(proof("next"), refuses));
            let (intent, _) = connect(&mut app, card);
            assert_eq!(intent, chat::Intent::RestoreExisting);
            if let Some(server) = server {
                let asked = server.join().unwrap();
                assert!(asked.contains(&Asked::Join), "{asked:?}");
                assert!(!asked.contains(&Asked::Restore), "{asked:?}");
            }
        }
    }
}

/// An agent that ended while its chat had no connection stays ended, however
/// often the daemon comes back or the computer wakes. Only its reader starts
/// it again.
#[test]
fn an_agent_that_ended_after_its_chat_was_attached_is_not_started_again() {
    if !in_private_home("an_agent_that_ended_after_its_chat_was_attached_is_not_started_again") {
        return;
    }
    for (code, message) in [
        (
            ProtocolErrorCode::TerminalNotFound,
            "The saved agent has ended; reopen it explicitly",
        ),
        (
            ProtocolErrorCode::TerminalUnavailable,
            "Exact native chat not found",
        ),
    ] {
        let mut app = test_app();
        let first = proof("first");
        let card = restored(&mut app, Provider::Claude, &first);
        let server = daemon(first, Answers::Attached);
        let (_, failure) = connect(&mut app, card);
        assert_eq!(failure, None);
        assert_eq!(server.join().unwrap(), [Asked::Attach]);
        assert!(!chat_runtime(&app, card).never_attached());

        lose(&mut app, card, Instant::now());
        make_attempt(&mut app, card);
        let (_, failure) = connect(&mut app, card);
        assert_eq!(failure.unwrap().recovery, chat::Recovery::Unreached);
        daemon_goes_and_comes_back(&mut app);
        let server = daemon(proof("next"), Answers::Refuses(code, message));
        let (intent, failure) = connect(&mut app, card);
        assert!(failure.is_some());
        assert_eq!(intent, chat::Intent::RestoreExisting);
        let asked = server.join().unwrap();
        assert!(!asked.contains(&Asked::Restore), "{asked:?}");

        for wakes in [false, true] {
            if wakes {
                drop(app.chat_computer_woke(Instant::now()));
            } else {
                daemon_goes_and_comes_back(&mut app);
            }
            if let Some(due) = app.chat_ui.reattach.due(card) {
                drop(app.pump_reattach(due));
            }
            if attempt(&app, card).is_some() {
                let server = daemon(proof("next"), Answers::Refuses(code, message));
                let (intent, _) = connect(&mut app, card);
                assert_eq!(intent, chat::Intent::RestoreExisting);
                assert!(!server.join().unwrap().contains(&Asked::Restore));
            }
        }
        let runtime = chat_runtime(&app, card);
        assert!(runtime.disconnected && !runtime.rejoin.follows());
    }
}

/// A daemon that can't start is started once for all the chats of a window,
/// not once for each time one of them asks. Someone who asks for a chat gets
/// one more try.
#[test]
fn saved_chats_share_one_start_of_their_daemon() {
    const NAME: &str = "saved_chats_share_one_start_of_their_daemon";
    // The daemon a program starts is the one beside it.
    let program = std::env::current_exe().unwrap();
    let beside;
    let program = if std::env::var_os(ROOT).is_some() {
        program
    } else {
        use std::os::unix::fs::PermissionsExt;
        beside = tempfile::tempdir_in(program.parent().unwrap()).unwrap();
        let linked = beside.path().join("window");
        std::fs::hard_link(&program, &linked).unwrap();
        let daemon = beside.path().join("cagentsd");
        std::fs::write(
            &daemon,
            "#!/bin/sh\necho start >> \"$HOME/starts\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&daemon, std::fs::Permissions::from_mode(0o755)).unwrap();
        linked
    };
    if !in_private_home_from(NAME, &program) {
        return;
    }
    let starts = || {
        let home = PathBuf::from(std::env::var_os(ROOT).unwrap());
        std::fs::read_to_string(home.join("starts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let mut app = test_app();
    let last = proof("last");
    let cards = [Provider::Claude, Provider::Antigravity, Provider::Codex]
        .map(|provider| restored(&mut app, provider, &last));
    for round in 0..3 {
        for card in cards {
            if round > 0 {
                make_attempt(&mut app, card);
            }
            let (intent, failure) = connect(&mut app, card);
            assert_eq!(intent, chat::Intent::Restore);
            let failure = failure.expect("no daemon runs");
            assert_eq!(failure.recovery, chat::Recovery::Unreached, "{failure:?}");
            assert_eq!(starts(), 1, "{failure:?}");
        }
    }

    let target = chat_runtime(&app, cards[0]).target;
    drop(app.update(Message::ChatUi(Action::Reconnect(target))));
    assert!(connect(&mut app, cards[0]).1.is_some());
    assert_eq!(starts(), 2);
    drop(app.update(Message::RetryCard(cards[1])));
    assert!(connect(&mut app, cards[1]).1.is_some());
    assert_eq!(starts(), 3);
}

/// Where the window may only join, as for an agent the daemon manages, nothing
/// starts one for a message. It comes back as soon as the chat is said not to
/// run.
#[test]
fn a_message_comes_back_at_once_where_the_window_may_only_join() {
    let mut app = test_app();
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(THREAD));
    let target = chat_runtime(&app, card).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .session
        .native_continuity = chat::NativeContinuity::RetainedClaudeActor {
        protocol: chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
    };
    let agent = crate::app::channel_ui::close_tests::agent(&chat_runtime(&app, card).session);
    app.workspace_model.agents.push(agent);
    lose_quietly(&mut app, card, Instant::now());
    make_attempt(&mut app, card);
    write(&mut app, card, "Go on.");
    submit(&mut app, card);
    assert_eq!(chat_runtime(&app, card).composer.text().trim(), "");
    refuse_as(&mut app, card, NOT_RUNNING);
    assert!(attempt(&app, card).is_none());
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.composer.text().trim(), "Go on.");
    assert!(!runtime.rejoin.follows() && !runtime.holds_until_connected());
}

/// A message sent while the window quietly reconnects asks for the agent, so
/// one that ended with its daemon is started for it and the message goes: also
/// where the attempt that is out only asks to join it.
#[test]
fn a_message_sent_during_the_quiet_reconnect_brings_an_ended_agent_back() {
    if !in_private_home("a_message_sent_during_the_quiet_reconnect_brings_an_ended_agent_back") {
        return;
    }
    let ended = [
        (
            ProtocolErrorCode::TerminalNotFound,
            "This conversation stopped when the background service disconnected.",
        ),
        (
            ProtocolErrorCode::TerminalUnavailable,
            "Exact native chat not found",
        ),
    ];
    for (code, message) in ended {
        for attempts in [0, 1, DELAYS.len()] {
            let mut app = test_app();
            let first = proof("first");
            let card = restored(&mut app, Provider::Claude, &first);
            let server = daemon(first, Answers::Attached);
            assert_eq!(connect(&mut app, card).1, None);
            server.join().unwrap();

            lose_quietly(&mut app, card, Instant::now());
            for attempt in 1..=attempts {
                make_attempt(&mut app, card);
                if attempt < attempts {
                    let (_, failure) = connect(&mut app, card);
                    assert_eq!(failure.unwrap().recovery, chat::Recovery::Unreached);
                }
            }
            write(&mut app, card, "Go on.");
            submit(&mut app, card);
            // An attempt that is already out only joins.
            if attempts > 0 {
                let server = daemon(proof("next"), Answers::Refuses(code, message));
                let (intent, failure) = connect(&mut app, card);
                assert!(failure.is_some());
                assert_eq!(intent, chat::Intent::RestoreExisting);
                assert!(!server.join().unwrap().contains(&Asked::Restore));
            }

            let attempt = app.chat_ui.attempt(card).expect("one for the message");
            assert_eq!(attempt.intent, chat::Intent::Restore, "after {attempts}");
            let server = daemon(proof("next"), Answers::Refuses(code, message));
            assert!(ask(&app, card).is_err());
            assert!(server.join().unwrap().contains(&Asked::Restore));
            assert_eq!(chat_runtime(&app, card).composer.text().trim(), "");
            assert_eq!(chat_runtime(&app, card).composer_note(), None);

            reconnect(&mut app, card);
            let runtime = chat_runtime(&app, card);
            let sent = runtime.commands.in_flight().expect("the message went");
            assert_eq!(sent.sent.as_deref(), Some("Go on."));
        }
    }
}
