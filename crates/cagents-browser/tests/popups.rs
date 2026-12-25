//! Windows the pages open, run for real against a local server: the person's
//! page and the window it opened reach each other, as a sign-in's popup must
//! to hand its answer back, and one the UI closes is closed to its page. An
//! agent's page has none opened for it.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

use cagents_browser::{
    agent,
    protocol::{Event, MouseButton, Opened, PaneId, Pointer, Request},
};
use support::{Host, PANE};

/// Opens the sign-in in a window at the first click, and takes the answer
/// that window sends.
const APP: &str = "<title>signed out</title><p>Sign in</p><script>\
    addEventListener('message', event => {\
      if (event.origin === location.origin) document.title = 'signed in as ' + event.data;\
    });\
    addEventListener('click', () => {\
      const opened = window.open('/signin', 'signin', 'width=400,height=300');\
      if (!opened) document.title = 'blocked';\
    }, {once: true});\
    </script>";
const SIGNIN: &str = "<title>sign in</title><script>\
    opener.postMessage('ada', location.origin); window.close();\
    </script>";
/// Opens a tab at the first click, by posting a form to it, and watches for
/// it to close.
const TAB: &str = "<title>opening</title><p>Show the rows</p><form method=post action=/posted target=tab>\
    <input name=rows value=all></form><script>\
    addEventListener('click', () => {\
      const tab = window.open('about:blank', 'tab');\
      document.forms[0].submit();\
      setInterval(() => { if (tab.closed) document.title = 'tab closed'; }, 50);\
    }, {once: true});\
    </script>";

/// Tries to open a window by itself as it loads, and again at the first click.
const EAGER: &str = "<title>loading</title><p>Read on</p><script>\
    const open = () => window.open('/signin', '_blank');\
    addEventListener('load', () => document.title = open() ? 'opened itself' : 'blocked');\
    addEventListener('click', open, {once: true});\
    </script>";

const LINK: &str = "<title>link</title><body style='margin:0'>\
    <a href=/signin style='display:block;height:300px'>Read on</a>";

fn answer(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut length = 0;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let page = match line.split_whitespace().nth(1) {
        Some("/app") => APP,
        Some("/signin") => SIGNIN,
        Some("/tab") => TAB,
        Some("/link") => LINK,
        Some("/eager") => EAGER,
        Some("/posted") if body == b"rows=all" => "<title>posted</title>",
        _ => "<title>not found</title>",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
}

fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    base
}

/// Clicks the page with `button`, which opens a window at the first click it takes, and
/// returns that window's address, whether it goes behind the page, and where it is open. Chromium drops
/// clicks until it has drawn the page, so it is clicked until it answers.
fn popup(host: &Host, button: MouseButton) -> (Option<String>, bool, Option<Opened>) {
    for _ in 0..30 {
        for action in [
            Pointer::Move,
            Pointer::Press { button },
            Pointer::Release { button },
        ] {
            host.send(Request::Pointer {
                pane: PANE,
                x: 100.0,
                y: 100.0,
                action,
            });
        }
        let popup = host.within(Duration::from_secs(1), |event| match event {
            Event::Popup {
                pane,
                url,
                background,
                gesture,
                opened,
            } => {
                assert_eq!(*pane, PANE);
                assert!(*gesture, "a click opened it");
                Some((url.clone(), *background, *opened))
            }
            _ => None,
        });
        if let Some(popup) = popup {
            return popup;
        }
    }
    panic!("the page opened no window")
}

fn titled(event: &Event, of: PaneId, wanted: &str) -> bool {
    matches!(event, Event::Title { pane, title: Some(title) } if *pane == of && title == wanted)
}

#[test]
fn a_sign_ins_window_answers_the_page_that_opened_it_and_closes_itself() {
    let base = serve();
    let host = Host::start("signin");
    host.open(format!("{base}/app"), None);
    let (url, background, opened) = popup(&host, MouseButton::Left);
    assert_eq!(url, Some(format!("{base}/signin")));
    assert!(!background);
    let opened = opened.expect("the window is open");
    assert!(opened.window, "it asked for a size, so for a window");
    assert_ne!(opened.pane, PANE);
    let (mut answered, mut closed) = (false, false);
    host.until(|event| {
        answered |= titled(event, PANE, "signed in as ada");
        closed |= matches!(event, Event::Closed { pane } if *pane == opened.pane);
        (answered && closed).then_some(())
    });
}

/// A page opens windows by a press alone. Its page is told none opened, as any
/// browser's popup blocker does, and the UI hears nothing of it.
#[test]
fn a_page_opens_a_window_by_a_press_and_not_by_itself() {
    let base = serve();
    let host = Host::start("eager");
    host.open(format!("{base}/eager"), None);
    host.until(|event| {
        assert!(!matches!(event, Event::Popup { .. }), "{event:?}");
        assert!(!titled(event, PANE, "opened itself"));
        titled(event, PANE, "blocked").then_some(())
    });
    let (url, _, opened) = popup(&host, MouseButton::Left);
    assert_eq!(url, Some(format!("{base}/signin")));
    assert!(opened.is_some());
}

#[test]
fn a_link_clicked_with_the_middle_button_opens_behind_its_page() {
    let base = serve();
    let host = Host::start("behind");
    host.open(format!("{base}/link"), None);
    let opens = popup(&host, MouseButton::Middle);
    assert_eq!(opens, (Some(format!("{base}/signin")), true, None));
    // The page is still there to be read, and pressed again.
    let opens = popup(&host, MouseButton::Middle);
    assert_eq!(opens, (Some(format!("{base}/signin")), true, None));
}

#[test]
fn a_link_clicked_with_the_middle_button_leaves_an_agents_page_where_it_is() {
    let base = serve();
    let host = Host::start("agent-behind");
    let profile = agent::Profile::new("popups-behind").expect("a profile name");
    host.open(format!("{base}/link"), Some(profile));
    for _ in 0..2 {
        let opens = popup(&host, MouseButton::Middle);
        assert_eq!(opens, (Some(format!("{base}/signin")), true, None));
    }
}

#[test]
fn a_tab_keeps_the_form_posted_to_it_and_is_closed_to_its_page_once_the_ui_closes_it() {
    let base = serve();
    let host = Host::start("tab");
    host.open(format!("{base}/tab"), None);
    let (_, _, opened) = popup(&host, MouseButton::Left);
    let opened = opened.expect("the tab is open");
    assert!(!opened.window, "it asked for no window of its own");
    host.until(|event| titled(event, opened.pane, "posted").then_some(()));
    host.send(Request::Close { pane: opened.pane });
    let (mut told, mut closed) = (false, false);
    host.until(|event| {
        told |= titled(event, PANE, "tab closed");
        closed |= matches!(event, Event::Closed { pane } if *pane == opened.pane);
        (told && closed).then_some(())
    });
}

#[test]
fn an_agents_page_has_no_window_opened_for_it() {
    let base = serve();
    let host = Host::start("agent");
    let profile = agent::Profile::new("popups-test").expect("a profile name");
    host.open(format!("{base}/app"), Some(profile));
    let opens = popup(&host, MouseButton::Left);
    assert_eq!(opens, (Some(format!("{base}/signin")), false, None));
    host.until(|event| titled(event, PANE, "blocked").then_some(()));
}
