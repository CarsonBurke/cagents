//! One host for every window of a cagents instance, run for real: its windows
//! share the sign-ins and nothing else, and it lives as long as any of them.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::time::Duration;

use cagents_browser::protocol::{Event, PROTOCOL_VERSION, PaneId, Request};
use support::{Host, PANE};

/// Longer than an idle host takes to end, and the start of another.
const SOON: Duration = Duration::from_secs(20);
/// Long enough for what would come by mistake to have come.
const A_WHILE: Duration = Duration::from_secs(1);

fn titled(event: &Event, title: &str) -> Option<PaneId> {
    match event {
        Event::Title {
            pane,
            title: Some(shown),
        } if shown == title => Some(*pane),
        _ => None,
    }
}

/// Opens `path` as the window's first page and waits for its title.
fn shows(window: &Host, base: &str, path: &str) {
    window.open(format!("{base}{path}"), None);
    let title = format!("/{path}");
    assert_eq!(window.until(|event| titled(event, &title)), PANE);
}

fn navigate(window: &Host, url: String) {
    window.send(Request::Navigate {
        pane: PANE,
        url,
        fresh: false,
    });
}

fn pages() -> String {
    support::serve(|path| format!("<title>{path}</title>"))
}

/// Both windows call their first page the same, and each acts on its own.
#[test]
fn windows_share_a_host_and_not_their_pages() {
    let base = pages();
    let one = Host::start("shared-host");
    let two = one.beside();
    shows(&one, &base, "one");
    shows(&two, &base, "two");

    navigate(&two, format!("{base}next"));
    two.until(|event| titled(event, "/next"));
    // Both call their page the same, so what an event says tells whose it is.
    let strayed = one.within(A_WHILE, |event| {
        let said = format!("{event:?}");
        (said.contains("/two") || said.contains("/next")).then_some(said)
    });
    assert_eq!(strayed, None);

    two.send(Request::Close { pane: PANE });
    two.until(|event| matches!(event, Event::Closed { pane: PANE }).then_some(()));
    navigate(&one, format!("{base}still"));
    one.until(|event| titled(event, "/still"));
}

#[test]
fn a_page_asks_only_the_window_that_shows_it() {
    let base = support::serve(|path| match path {
        "/asks" => {
            "<title>asks</title><script>setTimeout(() => alert('hello'), 100)</script>".into()
        }
        path => format!("<title>{path}</title>"),
    });
    let one = Host::start("shared-host-asks");
    let two = one.beside();
    shows(&one, &base, "one");
    two.open(format!("{base}asks"), None);
    two.until(|event| matches!(event, Event::Dialog { pane: PANE, .. }).then_some(()));
    let asked = one.within(A_WHILE, |event| {
        matches!(event, Event::Dialog { .. }).then_some(())
    });
    assert_eq!(asked, None);
}

#[test]
fn a_sign_in_in_one_window_is_one_in_the_others() {
    let base = support::serve(|path| match path {
        "/sign-in" => {
            "<script>document.cookie = 'who=ada; path=/'; document.title = '/sign-in'</script>"
                .into()
        }
        _ => "<script>document.title = document.cookie || 'signed out'</script>".into(),
    });
    let one = Host::start("shared-host-sign-in");
    let two = one.beside();
    shows(&one, &base, "sign-in");
    two.open(format!("{base}page"), None);
    two.until(|event| titled(event, "who=ada"));
}

/// The window that started the host is no more than another.
#[test]
fn the_host_ends_with_the_last_window_and_not_the_first() {
    let base = pages();
    let mut one = Host::start("shared-host-ends");
    let two = one.beside();
    shows(&one, &base, "one");
    shows(&two, &base, "two");

    one.leave();
    assert!(!one.exits(A_WHILE));
    navigate(&two, format!("{base}next"));
    two.until(|event| titled(event, "/next"));

    two.leave();
    assert!(one.exits(SOON), "no window has it");
    assert!(one.connect_as(PROTOCOL_VERSION).is_none());
}

/// It connects to a host that is about to close its door, finds none, or starts
/// one that has to wait for the profile, and has a working one each time.
#[test]
fn a_window_that_comes_as_the_host_ends_gets_a_working_one() {
    let base = pages();
    let first = Host::start("shared-host-race");
    let mut windows = vec![first.beside()];
    first.leave();
    for wait in [0, 5, 50, 200] {
        let last = windows.last().unwrap();
        shows(last, &base, "page");
        last.leave();
        std::thread::sleep(Duration::from_millis(wait));
        let next = last.beside();
        windows.push(next);
    }
    shows(windows.last().unwrap(), &base, "last");
}

#[test]
fn a_host_started_beside_another_sends_its_window_there() {
    let base = pages();
    let one = Host::start("shared-host-beside");
    let mut second = one.start_beside();
    let said = second.until(|event| Some(event.clone()));
    assert_eq!(said, Event::Shared);
    assert!(second.exits(SOON));
    shows(&one, &base, "still");
}

/// It is told which version the host is, is given nothing, and learns from its
/// socket when the host is gone, which it doesn't keep.
#[test]
fn a_window_of_another_version_waits_for_the_host_to_end() {
    let base = pages();
    let mut one = Host::start("shared-host-version");
    let other = one.connect_as(PROTOCOL_VERSION + 1).unwrap();
    other.until(|event| match event {
        Event::Ready { protocol, .. } => {
            assert_eq!(*protocol, PROTOCOL_VERSION);
            Some(())
        }
        other => panic!("{other:?}"),
    });
    other.open(format!("{base}other"), None);
    shows(&one, &base, "one");
    let said = other.within(A_WHILE, |event| Some(event.clone()));
    assert_eq!(said, None);

    one.leave();
    assert!(other.is_let_go(SOON));
    assert!(one.exits(SOON));
}

/// Each learns it from its socket, and any of them starts the next.
#[test]
fn a_host_that_crashes_leaves_the_profile_to_the_next() {
    let base = pages();
    let mut one = Host::start("shared-host-crash");
    let two = one.beside();
    shows(&two, &base, "two");
    one.kill();
    assert!(one.is_let_go(SOON));
    assert!(two.is_let_go(SOON));
    let next = two.beside();
    shows(&next, &base, "next");
}
