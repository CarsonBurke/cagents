//! One host for every window of a cagents instance, run for real: its windows
//! share the sign-ins and nothing else, and it lives as long as any of them.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use cagents_browser::{
    agent::Profile,
    protocol::{Event, PROTOCOL_VERSION, PaneId, Request},
};
use cagents_ids::BrowserId;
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

/// A page whose title says how often it was loaded, and which adds to it when
/// it is asked to go to `#more`: a page that moved goes on from there, and one
/// that was loaded again doesn't.
fn counted() -> String {
    let loads = std::sync::atomic::AtomicU32::new(0);
    support::serve(move |path| match path {
        "/counted" => {
            let load = loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            format!(
                "<title>load {load}</title><script>onhashchange = () => \
                 document.title += ' ' + location.hash.slice(1)</script>"
            )
        }
        path => format!("<title>{path}</title>"),
    })
}

fn agent() -> Profile {
    Profile::new("agent").unwrap()
}

fn is_elsewhere(window: &Host) -> bool {
    window.until(|event| match event {
        Event::Elsewhere {
            pane: PANE,
            elsewhere,
        } => Some(*elsewhere),
        _ => None,
    })
}

/// Two windows with one agent's page, which the first has. `shown` is whether
/// each shows it.
fn agents_page(name: &str, shown: [bool; 2]) -> (Host, Host, String) {
    let url = format!("{}counted", counted());
    let page = BrowserId::new();
    let one = Host::start(name);
    one.open_agents(url.clone(), agent(), page, shown[0]);
    one.until(|event| titled(event, "load 1"));
    let two = one.beside();
    two.open_agents(url.clone(), agent(), page, shown[1]);
    assert!(is_elsewhere(&two));
    // Which says what it waits for.
    two.until(|event| titled(event, "load 1"));
    (one, two, url)
}

/// It moves as it is, and moves only when asked while its window shows it.
#[test]
fn an_agents_page_is_in_the_window_that_asks_for_it() {
    let (one, two, url) = agents_page("shared-host-take", [true, true]);
    let moved = two.within(A_WHILE, |event| {
        matches!(event, Event::Elsewhere { .. } | Event::Title { .. }).then(|| format!("{event:?}"))
    });
    assert_eq!(moved, None);

    navigate(&one, format!("{url}#one"));
    one.until(|event| titled(event, "load 1 one"));
    two.until(|event| titled(event, "load 1 one"));
    two.send(Request::Take { pane: PANE });
    assert!(is_elsewhere(&one));
    assert!(!is_elsewhere(&two));
    two.until(|event| {
        matches!(event, Event::Address { pane: PANE, url } if url.ends_with("#one")).then_some(())
    });
    two.until(|event| titled(event, "load 1 one"));
    two.until(|event| matches!(event, Event::Frame { pane: PANE, .. }).then_some(()));
    navigate(&two, format!("{url}#two"));
    two.until(|event| titled(event, "load 1 one two"));

    // Going somewhere in it brings it back.
    navigate(&one, format!("{url}#three"));
    assert!(!is_elsewhere(&one));
    one.until(|event| titled(event, "load 1 one two three"));
    assert!(is_elsewhere(&two));
}

#[test]
fn an_agents_page_goes_to_the_window_that_shows_it() {
    let (one, two, _) = agents_page("shared-host-shown", [true, false]);
    let hides = |window: &Host, hidden| {
        window.send(Request::SetHidden {
            pane: PANE,
            hidden,
            covered: false,
        });
    };
    hides(&one, true);
    let moved = two.within(A_WHILE, |event| {
        matches!(event, Event::Elsewhere { .. }).then_some(())
    });
    assert_eq!(moved, None, "neither shows it");
    hides(&two, false);
    assert!(!is_elsewhere(&two));
    two.until(|event| titled(event, "load 1"));
    assert!(is_elsewhere(&one));
}

/// Each window shows a PDF in the page's place, which must not send the page
/// back and forth between them.
#[test]
fn an_agents_page_stays_behind_what_its_window_shows_in_its_place() {
    let (one, two, _) = agents_page("shared-host-covered", [true, true]);
    let sets = |window: &Host, hidden, covered| {
        window.send(Request::SetHidden {
            pane: PANE,
            hidden,
            covered,
        });
    };
    let moves = |window: &Host| {
        window.within(A_WHILE, |event| {
            matches!(event, Event::Elsewhere { .. }).then_some(())
        })
    };
    sets(&one, true, true);
    assert_eq!(moves(&two), None, "the person has it on screen there");
    sets(&one, true, false);
    assert!(!is_elsewhere(&two));
    assert!(is_elsewhere(&one));
    sets(&one, false, false);
    sets(&two, true, true);
    assert_eq!(moves(&one), None, "it is on screen in the other now");
}

#[test]
fn an_agents_page_stays_when_its_window_lets_go() {
    let (one, two, url) = agents_page("shared-host-hand-over", [true, true]);
    one.send(Request::Close { pane: PANE });
    one.until(|event| matches!(event, Event::Closed { pane: PANE }).then_some(()));
    assert!(!is_elsewhere(&two));
    two.until(|event| titled(event, "load 1"));

    let three = two.beside();
    let page = BrowserId::new();
    three.open_agents(url.clone(), agent(), page, true);
    three.until(|event| titled(event, "load 2"));
    let four = two.beside();
    four.open_agents(url, agent(), page, false);
    assert!(is_elsewhere(&four));
    // As when the window closes or crashes.
    three.leave();
    assert!(!is_elsewhere(&four));
    four.until(|event| titled(event, "load 2"));
}

/// It is over for the windows that wait for it too, which don't open it again.
#[test]
fn an_agents_page_that_closed_itself_is_over_where_it_is_awaited() {
    let over = Arc::new(AtomicBool::new(false));
    let served = over.clone();
    let base = support::serve(move |path| match path {
        "/over" => served.load(Ordering::Relaxed).to_string(),
        _ => "<title>open</title><script>setInterval(async () => { \
              if (await (await fetch('/over')).text() === 'true') close() }, 50)</script>"
            .into(),
    });
    let url = format!("{base}page");
    let page = BrowserId::new();
    let one = Host::start("shared-host-page-closes");
    one.open_agents(url.clone(), agent(), page, true);
    one.until(|event| titled(event, "open"));
    let two = one.beside();
    two.open_agents(url, agent(), page, true);
    assert!(is_elsewhere(&two));
    over.store(true, Ordering::Relaxed);
    let closed = |event: &Event| matches!(event, Event::Closed { pane: PANE }).then_some(());
    one.until(closed);
    two.until(closed);
}

/// The one that ends isn't handed on: a window that waits opens its own.
#[test]
fn an_agents_page_that_crashed_opens_anew_where_it_is_awaited() {
    let (one, two, _) = agents_page("shared-host-page-crash", [true, true]);
    one.kill_pages();
    one.until(|event| matches!(event, Event::Terminated { pane: PANE, .. }).then_some(()));
    one.send(Request::Close { pane: PANE });
    assert!(!is_elsewhere(&two));
    two.until(|event| titled(event, "load 2"));
}
