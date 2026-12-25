use std::{os::unix::net::UnixStream, sync::Arc, thread};

use super::{super::serve_fixture_user, *};
use crate::{
    chat::runtime::Handle,
    host::{
        agent_execution::{begin_work, fixture_chat},
        service::test_host,
    },
    model::{LaunchRecipe, TerminalId},
    terminal::RenderStreamFixture,
    terminal_ipc::{
        ServerEnvelope, ServerMessage, TerminalDescriptor,
        any_version::{Ask, PREPARE, UPDATE, ask_on},
    },
};

fn asked(stream: &mut UnixStream, ask: &Ask) -> Answer {
    ask_on(stream, ask, Instant::now() + Duration::from_secs(5)).unwrap()
}

fn host_terminal(host: &SharedHost) -> RenderStreamFixture {
    terminal_with(host, TerminalId::new())
}

fn terminal_with(host: &SharedHost, id: TerminalId) -> RenderStreamFixture {
    let terminal = RenderStreamFixture::new(|_| {});
    let recipe = LaunchRecipe::shell("/repo".into()).unwrap();
    let mut state = host.lock().unwrap();
    state.register_client(9);
    state.reserve_spawn(id).unwrap();
    state
        .finish_spawn(
            9,
            TerminalDescriptor::relaunchable(id, recipe, None).session,
            terminal.handle.clone(),
            false,
        )
        .unwrap();
    terminal
}

#[test]
fn a_client_of_any_version_learns_who_serves_and_what_runs() {
    let host = test_host();
    let _terminal = host_terminal(&host);
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let served = Arc::clone(&host);
    let service = thread::spawn(move || serve_fixture_user(peer, 1, served));

    let hello = asked(&mut stream, &Ask::new(HELLO)).hello.unwrap();
    assert_eq!(hello.version, crate::version());
    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert_eq!(hello.pid, std::process::id());
    assert_eq!(hello.turn, host.turn());
    assert!(hello.serving);
    // The rest on the same connection, however many.
    let status = asked(&mut stream, &Ask::new(STATUS)).status.unwrap();
    assert_eq!((status.chats, status.terminals), (0, 1));
    assert!(status.serving && !status.stopping);
    // Whoever installed this one also brings its next version.
    assert_eq!((status.next, status.preparing), (None, None));
    let refused = asked(&mut stream, &Ask::new(PREPARE)).refused.unwrap();
    assert_eq!(refused.reason.as_deref(), Some(Refused::INSTALLER));
    let work = asked(&mut stream, &Ask::new(WORK)).work.unwrap();
    let [session] = work.sessions.as_slice() else {
        panic!("{work:?}");
    };
    assert_eq!(session.kind, "terminal");
    assert_eq!(session.state, None);
    assert_eq!(session.directory.as_deref(), Some("/repo".as_ref()));
    // A word this service doesn't answer leaves the connection open for others.
    let answer = asked(&mut stream, &Ask::new("dance"));
    assert_eq!(answer.unsupported.as_deref(), Some("dance"));
    let nowhere = asked(&mut stream, &Ask::new(UPDATE)).refused.unwrap();
    assert!(!nowhere.retry, "{nowhere:?}");
    // Only a version on trial goes because one of its windows crashed.
    let answer = asked(&mut stream, &Ask::new(WINDOW_FAILED));
    assert_eq!(answer.window_failed, Some(Accepted { accepted: false }));
    drop(stream);
    service.join().unwrap();
}

#[test]
fn a_stop_says_what_it_would_end_and_goes_on_only_when_told_to() {
    let host = test_host();
    let _terminal = host_terminal(&host);
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let served = Arc::clone(&host);
    let service = thread::spawn(move || serve_fixture_user(peer, 1, served));

    let refused = asked(&mut stream, &Ask::new(STOP)).refused.unwrap();
    assert_eq!(refused.why, "Stopping would end 1 terminal");
    assert_eq!(refused.reason.as_deref(), Some(Refused::WORK));
    assert!(!host.lock().unwrap().is_shutting_down());

    // Something no listing shows yet would be lost unsaid.
    let starting = TerminalId::new();
    host.lock().unwrap().reserve_spawn(starting).unwrap();
    let refused = asked(&mut stream, &Ask::new(STOP)).refused.unwrap();
    assert!(refused.retry, "{refused:?}");
    host.lock().unwrap().cancel_spawn(starting);

    let accepted = asked(
        &mut stream,
        &Ask {
            anyway: true,
            ..Ask::new(STOP)
        },
    );
    assert_eq!(accepted.stop, Some(Accepted { accepted: true }));
    service.join().unwrap();
    assert!(host.lock().unwrap().is_shutting_down());
}

#[test]
fn a_stop_waits_for_a_message_that_no_chat_shows_yet() {
    let host = test_host();
    let id = TerminalId::new();
    let (at_rest, _provider) = Handle::fixture_remote_attachment_pair();
    fixture_chat(&host, id, at_rest.clone());
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let served = Arc::clone(&host);
    let service = thread::spawn(move || serve_fixture_user(peer, 1, served));

    let sending = begin_work(&host, id, &at_rest);
    let refused = asked(&mut stream, &Ask::new(STOP)).refused.unwrap();
    assert_eq!(refused.why, "A message is just being sent");
    assert!(refused.retry);
    assert!(!host.lock().unwrap().is_shutting_down());

    sending.finish(false);
    let accepted = asked(&mut stream, &Ask::new(STOP));
    assert_eq!(accepted.stop, Some(Accepted { accepted: true }));
    service.join().unwrap();
}

#[test]
fn a_terminal_that_shows_a_chat_is_named_before_it_ends() {
    let host = test_host();
    let stopped = |host: &SharedHost| {
        let (mut stream, peer) = UnixStream::pair().unwrap();
        let service = {
            let host = Arc::clone(host);
            thread::spawn(move || serve_fixture_user(peer, 1, host))
        };
        let refused = asked(&mut stream, &Ask::new(STOP)).refused.unwrap();
        assert_eq!(refused.why, "Stopping would end 1 terminal");
        let work = asked(&mut stream, &Ask::new(WORK)).work.unwrap();
        drop(stream);
        service.join().unwrap();
        assert!(!host.lock().unwrap().is_shutting_down());
        let [session] = work.sessions.as_slice() else {
            panic!("{work:?}");
        };
        session.kind.clone()
    };
    let id = TerminalId::new();
    let _terminal = terminal_with(&host, id);
    let (at_rest, _) = Handle::fixture_remote_attachment_pair();
    fixture_chat(&host, id, at_rest);
    let shown = status(&host);
    assert_eq!((shown.chats, shown.terminals), (1, 1));
    assert_eq!(stopped(&host), "chat");

    // The terminal lives on when the chat's own process has ended.
    host.lock().unwrap().chats.remove(&id).unwrap();
    fixture_chat(&host, id, Handle::fixture_ended_remote());
    let shown = status(&host);
    assert_eq!((shown.chats, shown.terminals), (0, 1));
    assert_eq!(stopped(&host), "terminal");
}

#[test]
fn a_chat_and_its_terminal_have_one_agent() {
    assert_eq!(busier(Session::IDLE, Session::WORKING), Session::WORKING);
    assert_eq!(
        busier(Session::WAITING, Session::LEFT_RUNNING),
        Session::WAITING
    );
    assert_eq!(busier(Session::IDLE, Session::IDLE), Session::IDLE);
}

#[test]
fn a_service_that_ends_says_so_however_often_it_is_asked() {
    let host = test_host();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let served = Arc::clone(&host);
    let service = thread::spawn(move || serve_fixture_user(peer, 1, served));
    asked(&mut stream, &Ask::new(HELLO)).hello.unwrap();
    // It isn't told in the ordinary protocol, which it may not read.
    let delivery = Arc::clone(&host.lock().unwrap().clients[&1]);
    let notice = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: None,
        proof: host.lock().unwrap().proof().clone(),
        message: ServerMessage::HostShuttingDown,
    };
    assert!(delivery.push(notice).is_err());
    let accepted = asked(&mut stream, &Ask::new(STOP));
    assert_eq!(accepted.stop, Some(Accepted { accepted: true }));
    service.join().unwrap();

    host.lock().unwrap().close_ordinary_exit_registration();
    let (mut stream, peer) = UnixStream::pair().unwrap();
    let service = {
        let host = Arc::clone(&host);
        thread::spawn(move || stop(&host, 2, &peer, false))
    };
    let accepted = ask_on(
        &mut stream,
        &Ask::new(STOP),
        Instant::now() + Duration::from_secs(5),
    );
    assert_eq!(accepted.unwrap().stop, Some(Accepted { accepted: true }));
    service.join().unwrap().unwrap();
}

#[test]
fn an_agents_program_learns_who_serves_and_nothing_else() {
    let host = test_host();
    let ask = |word: &str, agents_program: bool| {
        let (mut stream, peer) = UnixStream::pair().unwrap();
        let host = Arc::clone(&host);
        let service = thread::spawn(move || {
            let peer_of = LazyCell::new(|| {
                assert!(agents_program, "nobody asked who that is");
                Peer {
                    pid: None,
                    person_shell: false,
                    requires_session_authority: true,
                }
            });
            let ask = read_ask(&mut &peer).unwrap().unwrap();
            assert!(ask.is_ok());
            serve(&host, 1, &peer, ask, &peer_of);
        });
        let answer = asked(&mut stream, &Ask::new(word));
        drop(stream);
        service.join().unwrap();
        answer
    };
    assert!(ask(HELLO, false).hello.is_some());
    assert!(ask(STATUS, false).status.is_some());
    assert!(ask(WORK, true).refused.is_some());
    assert!(ask(STOP, true).refused.is_some());
    let refused = ask(PREPARE, true).refused.unwrap();
    assert_eq!(refused.reason.as_deref(), Some(Refused::CALLER));
    assert!(!host.lock().unwrap().is_shutting_down());
}

#[test]
fn a_loss_is_told_in_a_sentence() {
    let status = |terminals, working, waiting| Status {
        terminals,
        working,
        waiting,
        ..Status::default()
    };
    assert_eq!(loss(&status(0, 0, 0)), None);
    assert_eq!(
        loss(&Status {
            left_running: 1,
            ..status(2, 1, 0)
        })
        .as_deref(),
        Some(
            "Stopping would end 2 terminals and what 1 agent left running, and interrupt 1 agent \
             that hasn't finished"
        )
    );
    assert_eq!(
        loss(&status(2, 1, 0)).as_deref(),
        Some("Stopping would end 2 terminals, and interrupt 1 agent that hasn't finished")
    );
    assert_eq!(
        loss(&status(0, 1, 1)).as_deref(),
        Some("Stopping would interrupt 2 agents that haven't finished")
    );
}

#[test]
fn a_chat_that_was_lost_sight_of_counts_as_at_work() {
    assert_eq!(
        word(ActivityState::Unknown, Surface::Chat),
        Session::WORKING
    );
    assert_eq!(
        word(ActivityState::LeftRunning, Surface::Chat),
        Session::LEFT_RUNNING
    );
    assert_eq!(word(ActivityState::Scheduled, Surface::Chat), Session::IDLE);
}

#[test]
fn a_version_says_whether_it_answers_the_windows_that_are_open() {
    let home = tempfile::tempdir().unwrap();
    // The temporary folder's own name may be a link.
    let prefix = home.path().canonicalize().unwrap();
    let ours = u32::from(PROTOCOL_VERSION);
    let version = |name: &str, speaks: Option<(u32, u32)>| {
        let root = prefix.join("versions").join(name);
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let program = root.join("bin/cagentsd");
        std::fs::write(&program, "").unwrap();
        if let Some((oldest, newest)) = speaks {
            let hash = "0".repeat(64);
            let list = serde_json::json!({
                "schema": 1, "product": "cagents", "version": "0.2.21",
                "target": "x86_64-unknown-linux-gnu", "source_commit": "0123abc",
                "protocol": newest, "oldest_protocol": oldest,
                "pieces": {"name": "cagents.pieces", "size": 1, "sha256": hash},
                "files": [{"path": "bin/cagentsd", "mode": 0o755, "size": 0, "sha256": hash,
                           "part": "base", "piece": {"offset": 0, "size": 1, "sha256": hash}}],
            });
            std::fs::write(
                root.join(crate::install::LIST_NAME),
                serde_json::to_vec(&list).unwrap(),
            )
            .unwrap();
        }
        program
    };
    let same = version("same", Some((ours, ours)));
    let newer = version("newer", Some((ours, ours + 1)));
    let far = version("far", Some((ours + 1, ours + 2)));
    let silent = version("silent", None);
    // Without the marker it is no installation, and nothing is known.
    assert!(answers_windows(&far));
    std::fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    assert!(answers_windows(&same));
    assert!(answers_windows(&newer));
    assert!(answers_windows(&silent));
    assert!(!answers_windows(&far));
}

/// It holds the launch fence itself until then.
#[test]
fn a_service_that_still_starts_says_so_when_an_update_is_asked_for() {
    let host = test_host();
    let tree = tempfile::tempdir().unwrap();
    std::fs::create_dir(tree.path().join("bin")).unwrap();
    std::fs::write(tree.path().join("bin/cagentsd"), "").unwrap();
    host.lifecycle().taking_up().begin();
    let refused = update(&host, Some(tree.path())).unwrap_err();
    assert!(refused.retry && refused.reason.is_none(), "{refused:?}");
}
