//! Finding text in a page and zooming it, run for real.
//!
//! It needs the CEF runtime the build linked, and no display.

mod support;

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    time::Duration,
};

use cagents_browser::protocol::{Event, PaneId, Request};
use support::{Host, PANE};

const PAGE: &str = "<title>page</title><p>Owl one<p>owl two<p>owl three";

/// Every address answers with [`PAGE`].
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                    line.clear();
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
            });
        }
    });
    base
}

fn open(name: &str) -> (Host, String) {
    let base = serve();
    let host = Host::start(name);
    host.open(base.clone(), None);
    host.until(|event| matches!(event, Event::Loading { loading: false, .. }).then_some(()));
    (host, base)
}

fn find(text: &str, match_case: bool, forward: bool, next: bool) -> Request {
    Request::Find {
        pane: PANE,
        text: text.into(),
        match_case,
        forward,
        next,
    }
}

fn found(host: &Host, wanted: (u32, u32)) {
    let mut said = Vec::new();
    let reached = host.within(Duration::from_secs(10), |event| match event {
        Event::Found { current, total, .. } => {
            said.push((*current, *total));
            (said.last() == Some(&wanted)).then_some(())
        }
        _ => None,
    });
    assert!(reached.is_some(), "wanted {wanted:?}, but it said {said:?}");
}

#[test]
fn finding_counts_the_matches_and_steps_through_them() {
    let (host, base) = open("find");
    host.send(find("owl", false, true, false));
    found(&host, (1, 3));
    host.send(find("owl", false, true, true));
    found(&host, (2, 3));
    host.send(find("owl", false, false, true));
    found(&host, (1, 3));
    host.send(find("owl", true, true, false));
    found(&host, (1, 2));
    // The case makes no difference to this one, which is still counted anew.
    host.send(find("owl three", true, true, false));
    found(&host, (1, 1));
    host.send(find("owl three", false, true, false));
    found(&host, (1, 1));
    host.send(find("badger", false, true, false));
    found(&host, (0, 0));
    // The page loaded again is searched from its start for the same text.
    host.send(find("owl", false, true, false));
    found(&host, (1, 3));
    host.send(find("owl", false, true, true));
    found(&host, (2, 3));
    host.send(Request::Navigate {
        pane: PANE,
        url: format!("{base}again"),
        fresh: false,
    });
    host.until(|event| matches!(event, Event::Loading { loading: false, .. }).then_some(()));
    host.send(find("owl", false, true, false));
    found(&host, (1, 3));
}

#[test]
fn zooming_reports_each_size_and_a_site_keeps_its_own() {
    let (host, base) = open("zoom");
    let zoomed = |wanted: u32| {
        host.until(|event| match event {
            Event::Zoomed { percent, .. } => (*percent == wanted).then_some(()),
            _ => None,
        });
    };
    let zoom = |step| host.send(Request::Zoom { pane: PANE, step });
    let go = |url: String| {
        host.send(Request::Navigate {
            pane: PANE,
            url,
            fresh: false,
        });
    };
    zoom(1);
    zoomed(110);
    zoom(1);
    zoomed(125);
    // The same server under another name is another site.
    go(base.replace("127.0.0.1", "localhost"));
    zoomed(100);
    go(base);
    zoomed(125);
    zoom(0);
    zoomed(100);
}

#[test]
fn panes_on_one_site_zoom_together() {
    let (host, base) = open("zoom-together");
    let other = PaneId(2);
    host.open_in(other, base, None);
    let both = |wanted: u32| {
        let mut waiting = vec![PANE, other];
        host.until(|event| {
            if let Event::Zoomed { pane, percent } = event
                && *percent == wanted
            {
                waiting.retain(|waits| waits != pane);
            }
            waiting.is_empty().then_some(())
        });
    };
    host.until(|event| match event {
        Event::Loading { pane, loading } => (*pane == other && !loading).then_some(()),
        _ => None,
    });
    host.send(Request::Zoom {
        pane: PANE,
        step: 1,
    });
    both(110);
    host.send(Request::Zoom {
        pane: other,
        step: 0,
    });
    both(100);
}
