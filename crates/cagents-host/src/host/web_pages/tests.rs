use super::*;
use crate::{
    control::{ControlClient, ControlError},
    host::{client::serve_fixture_user, state::HostState},
    model::{HostSessionProof, TerminalId},
    notifications::Presence,
};
use std::{os::unix::net::UnixStream, sync::Arc, thread, time::Instant};

const URL: &str = "https://example.test/login?code=1";

fn host(name: &str) -> SharedHost {
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(name),
        boot_id: crate::model::BootId::new(name),
        host_incarnation: crate::model::HostIncarnation::new(name),
    };
    Arc::new(crate::host::state::HostLock::new(HostState::new(proof)))
}

/// A window named `slot` that shows `session`, with the keyboard or not.
fn window(host: &SharedHost, client: ClientId, slot: &str, session: TerminalId, focused: bool) {
    host.lock().unwrap().register_client(client);
    host.watchers().watch_notifications(
        client,
        Presence {
            window: slot.into(),
            sessions: vec![session],
            focused: focused.then_some(session),
            ..Default::default()
        },
        None,
    );
}

fn page(session: TerminalId, url: &str) -> Page {
    Page {
        session,
        url: url.into(),
    }
}

/// Offers `page` while another thread waits for `client` to be told of it and
/// then does `then`.
fn offered_while(
    host: &SharedHost,
    client: ClientId,
    page: Page,
    then: impl FnOnce() + Send,
) -> bool {
    let queue = host.watchers().delivery(client).unwrap();
    thread::scope(|scope| {
        scope.spawn(move || {
            queue.pop().expect("the window is told");
            then();
        });
        offer(host, page, Duration::from_secs(20))
    })
}

#[test]
fn a_page_goes_to_the_window_elsewhere_that_shows_its_session() {
    let host = host("page-route");
    let (shown, hidden) = (TerminalId::new(), TerminalId::new());
    window(&host, 1, "main", shown, false);
    window(&host, 2, "device-0123456789abcdef", shown, true);
    window(&host, 3, "device-fedcba9876543210", hidden, true);
    let start = Instant::now();
    let long = Duration::from_secs(60);

    // No window has asked for pages, as with an older cagents elsewhere.
    assert!(!offer(&host, page(shown, URL), long));
    for client in [1, 2, 3] {
        assert!(host.web_pages().take(client).is_empty());
    }
    // One that no window shows, or only this computer's own.
    assert!(!offer(&host, page(TerminalId::new(), URL), long));
    host.web_pages().forget(2);
    assert!(!offer(&host, page(shown, URL), long));
    assert!(host.web_pages().take(2).is_empty());
    assert!(start.elapsed() < long, "nothing waits for no one");

    assert!(offered_while(&host, 2, page(shown, URL), || {
        assert!(host.web_pages().take(3).is_empty(), "it is the other's");
        assert_eq!(host.web_pages().take(2), [page(shown, URL)]);
    }));
    assert!(host.web_pages().take(2).is_empty(), "it shows once");
}

#[test]
fn a_page_opens_here_while_this_computers_screen_is_in_use() {
    let host = host("page-here");
    let session = TerminalId::new();
    window(&host, 1, "main", session, true);
    window(&host, 2, "device-0123456789abcdef", session, true);
    host.web_pages().take(2);
    let start = Instant::now();
    assert!(!offer(&host, page(session, URL), Duration::from_secs(60)));
    assert!(start.elapsed() < Duration::from_secs(60));
}

/// A window whose link died must not swallow the page, nor show it after it
/// opened here.
#[test]
fn a_page_no_window_takes_is_withdrawn() {
    let host = host("page-withdrawn");
    let session = TerminalId::new();
    window(&host, 2, "device-0123456789abcdef", session, true);
    host.web_pages().take(2);
    assert!(!offer(&host, page(session, URL), Duration::from_millis(1)));
    assert!(host.web_pages().take(2).is_empty());

    // It was told of that one.
    assert!(host.watchers().delivery(2).unwrap().pop().is_some());
    assert!(!offered_while(&host, 2, page(session, URL), || {
        host.web_pages().forget(2);
    }));
}

#[test]
fn a_sessions_newest_page_replaces_the_one_that_waits() {
    let host = host("page-newest");
    let session = TerminalId::new();
    window(&host, 2, "device-0123456789abcdef", session, true);
    host.web_pages().take(2);
    let newest = "https://example.test/2";
    let long = Duration::from_secs(20);
    let queue = host.watchers().delivery(2).unwrap();
    thread::scope(|scope| {
        let first = scope.spawn(|| offer(&host, page(session, URL), long));
        queue.pop().expect("the window is told, so the first waits");
        let second = scope.spawn(|| offer(&host, page(session, newest), long));
        assert!(first.join().unwrap(), "the newer one took its place");
        assert_eq!(host.web_pages().take(2), [page(session, newest)]);
        assert!(second.join().unwrap());
    });
}

#[test]
fn only_the_person_takes_pages_and_only_a_session_offers_one() {
    use crate::agent_execution::{Authority, Lineage};

    let host = host("page-standing");
    host.client_standing()
        .lock()
        .agent_clients
        .insert(2, Lineage(TerminalId::new()));
    let connect = |client_id| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let daemon_host = Arc::clone(&host);
        let daemon = thread::spawn(move || serve_fixture_user(peer, client_id, daemon_host));
        (ControlClient::from_stream(stream).unwrap(), daemon)
    };
    let code = |error| match error {
        ControlError::Remote { code, .. } => code,
        error => panic!("{error}"),
    };
    let soon = || Instant::now() + Duration::from_secs(20);

    let (mut agent, daemon) = connect(2);
    assert_eq!(
        code(agent.take_web_pages().unwrap_err()),
        ProtocolErrorCode::PermissionDenied
    );
    assert!(host.web_pages().takers().is_empty());
    // Nor by an authority no session holds.
    assert_eq!(
        code(
            agent
                .offer_web_page(Authority::session("forged".into()), URL.into(), soon())
                .unwrap_err()
        ),
        ProtocolErrorCode::PermissionDenied
    );
    drop(agent);
    daemon.join().unwrap();

    let (mut person, daemon) = connect(1);
    assert!(person.take_web_pages().unwrap().is_empty());
    assert_eq!(host.web_pages().takers(), BTreeSet::from([1]));
    // A page of no session has no pane to show it on.
    assert!(
        !person
            .offer_web_page(Authority::default(), URL.into(), soon())
            .unwrap()
    );
    assert_eq!(
        code(
            person
                .offer_web_page(Authority::default(), "file:///etc/passwd".into(), soon())
                .unwrap_err()
        ),
        ProtocolErrorCode::InvalidRequest
    );
    drop(person);
    daemon.join().unwrap();
    assert!(
        host.web_pages().takers().is_empty(),
        "it ends with its connection"
    );
}
