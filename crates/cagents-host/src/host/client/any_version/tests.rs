use std::{os::unix::net::UnixStream, sync::Arc, thread};

use super::{super::serve_fixture_user, *};
use crate::{
    host::service::test_host,
    model::{LaunchRecipe, TerminalId},
    terminal::RenderStreamFixture,
    terminal_ipc::{TerminalDescriptor, any_version::ask_on},
};

fn asked(stream: &mut UnixStream, ask: &Ask) -> Answer {
    ask_on(stream, ask, Instant::now() + Duration::from_secs(5)).unwrap()
}

fn host_terminal(host: &SharedHost) -> RenderStreamFixture {
    let terminal = RenderStreamFixture::new(|_| {});
    let id = TerminalId::new();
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
    assert!(hello.serving);
    // The rest on the same connection, however many.
    let status = asked(&mut stream, &Ask::new(STATUS)).status.unwrap();
    assert_eq!((status.chats, status.terminals), (0, 1));
    assert!(status.serving && !status.stopping);
    let work = asked(&mut stream, &Ask::new(WORK)).work.unwrap();
    let [session] = work.sessions.as_slice() else {
        panic!("{work:?}");
    };
    assert_eq!(session.kind, "terminal");
    assert_eq!(session.state, None);
    assert_eq!(session.directory.as_deref(), Some("/repo".as_ref()));
    assert_eq!(
        asked(&mut stream, &Ask::new("dance"))
            .unsupported
            .as_deref(),
        Some("dance")
    );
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
    assert!(!host.lock().unwrap().is_shutting_down());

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
        loss(&status(2, 1, 0)).as_deref(),
        Some("Stopping would end 2 terminals and interrupt 1 agent that hasn't finished")
    );
    assert_eq!(
        loss(&status(0, 1, 1)).as_deref(),
        Some("Stopping would interrupt 2 agents that haven't finished")
    );
}
