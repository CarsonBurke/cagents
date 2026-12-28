//! The host's link to the daemon that agents drive its pages through, with this
//! test as both the window and the daemon, run for real.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{os::unix::net::UnixStream, time::Duration};

use cagents_browser::{
    agent::Profile,
    protocol::{Event, Request},
};
use cagents_ids::BrowserId;
use cagents_os::browser_devtools::{self as devtools, Kind, Notice, Report};
use serde_json::{Value, json};
use support::{Host, PANE};

/// The daemon's end of the relay.
struct Daemon(UnixStream);

impl Daemon {
    /// Connects once the host asks its window to.
    fn connect(host: &Host) -> Self {
        host.until(|event| matches!(event, Event::RelayWanted).then_some(()));
        let (hosts, ours) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        host.send_relay(&hosts);
        let mut daemon = Self(ours);
        assert_eq!(daemon.notice(), Notice::Reports);
        daemon
    }

    fn notice(&mut self) -> Notice {
        let mut body = Vec::new();
        loop {
            match devtools::read_frame(&mut self.0, &mut body).unwrap() {
                Some(Kind::Notice) => return serde_json::from_slice(&body).unwrap(),
                Some(_) => {}
                None => panic!("the host closed the daemon's socket"),
            }
        }
    }

    /// Calls a DevTools method and returns its result.
    fn call(&mut self, mut request: Value) -> Value {
        request["id"] = json!(7);
        devtools::write_frame(&mut self.0, Kind::Cdp, request.to_string().as_bytes()).unwrap();
        let mut body = Vec::new();
        loop {
            match devtools::read_frame(&mut self.0, &mut body).unwrap() {
                Some(Kind::Cdp) => {
                    let message: Value = serde_json::from_slice(&body).unwrap();
                    if message["id"] == 7 {
                        assert!(message.get("error").is_none(), "{message}");
                        return message["result"].clone();
                    }
                }
                Some(_) => {}
                None => panic!("the host closed the daemon's socket"),
            }
        }
    }

    /// The targets the browser lists as this daemon starts to discover them,
    /// as the daemon does for each socket it gets.
    fn discover(&mut self) -> Vec<String> {
        self.call(json!({
            "method": "Target.setDiscoverTargets",
            "params": { "discover": false },
        }));
        let request = json!({
            "id": 8,
            "method": "Target.setDiscoverTargets",
            "params": { "discover": true },
        });
        devtools::write_frame(&mut self.0, Kind::Cdp, request.to_string().as_bytes()).unwrap();
        let mut body = Vec::new();
        let mut targets = Vec::new();
        loop {
            match devtools::read_frame(&mut self.0, &mut body).unwrap() {
                Some(Kind::Cdp) => {
                    let message: Value = serde_json::from_slice(&body).unwrap();
                    if message["id"] == 8 {
                        return targets;
                    }
                    if message["method"] == "Target.targetCreated" {
                        let target = &message["params"]["targetInfo"]["targetId"];
                        targets.push(target.as_str().unwrap().to_owned());
                    }
                }
                Some(_) => {}
                None => panic!("the host closed the daemon's socket"),
            }
        }
    }

    /// What the page `target` works out `expression` to be.
    fn evaluate(&mut self, target: &str, expression: &str) -> Value {
        let attached = self.call(json!({
            "method": "Target.attachToTarget",
            "params": { "targetId": target, "flatten": true },
        }));
        self.call(json!({
            "method": "Runtime.evaluate",
            "sessionId": attached["sessionId"],
            "params": { "expression": expression },
        }))["result"]["value"]
            .clone()
    }

    fn report(&mut self, browsers: Vec<BrowserId>) {
        devtools::write_report(&mut self.0, &Report::Connected { browsers }).unwrap();
    }
}

fn connected(host: &Host) -> bool {
    host.until(|event| match event {
        Event::Connected { pane, connected } => {
            assert_eq!(*pane, PANE);
            Some(*connected)
        }
        _ => None,
    })
}

#[test]
fn an_agents_page_is_driven_through_each_daemon_that_connects() {
    let host = Host::start_relaying("devtools-relay");
    let mut daemon = Daemon::connect(&host);
    let page = BrowserId::new();
    host.open_known(
        "data:text/html,<title>driven</title>".into(),
        Profile::new("agent").unwrap(),
        page,
    );
    let Notice::Target { browser, target } = daemon.notice() else {
        panic!("the host didn't say which page opened");
    };
    assert_eq!(browser, page);
    assert!(daemon.discover().contains(&target));
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));
    daemon.report(vec![page]);
    assert!(connected(&host));

    // A daemon that restarts learns the same page over a new socket.
    drop(daemon);
    assert!(!connected(&host), "no agent reaches it without a daemon");
    let mut daemon = Daemon::connect(&host);
    assert_eq!(
        daemon.notice(),
        Notice::Target {
            browser: page,
            target: target.clone(),
        }
    );
    assert!(daemon.discover().contains(&target), "it is listed again");
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));

    host.send(Request::Close { pane: PANE });
    assert_eq!(daemon.notice(), Notice::Gone { browser: page });
}

/// The window that handed over the daemon's socket may go: an agent at work in
/// another window's page goes on, and that window gives the next socket.
#[test]
fn an_agent_goes_on_in_a_page_whose_neighbour_left() {
    let first = Host::start_relaying("devtools-relay-shared");
    let mut daemon = Daemon::connect(&first);
    let second = first.beside();
    let page = BrowserId::new();
    second.open_known(
        "data:text/html,<title>driven</title>".into(),
        Profile::new("agent").unwrap(),
        page,
    );
    let Notice::Target { target, .. } = daemon.notice() else {
        panic!("the host didn't say which page opened");
    };
    assert!(daemon.discover().contains(&target));
    // It goes on as the page moves to and fro.
    first.open_known(
        "data:text/html,unused".into(),
        Profile::new("agent").unwrap(),
        page,
    );
    first.send(Request::Take { pane: PANE });
    first.until(|event| {
        matches!(
            event,
            Event::Elsewhere {
                elsewhere: false,
                ..
            }
        )
        .then_some(())
    });
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));

    first.leave();
    assert!(first.is_let_go(Duration::from_secs(10)));
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));

    drop(daemon);
    let mut daemon = Daemon::connect(&second);
    assert!(matches!(daemon.notice(), Notice::Target { browser, .. } if browser == page));
    assert!(
        daemon.discover().contains(&target),
        "the moved page is listed again"
    );
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));
}

/// The window that started the host may show another device: it is never asked
/// for a socket, and agents here reach their pages once one that can give it
/// comes.
#[test]
fn a_window_on_another_device_leaves_the_socket_to_one_on_this() {
    let remote = Host::start_unrelaying("devtools-relay-remote");
    let local = remote.beside();
    let mut daemon = Daemon::connect(&local);
    let page = BrowserId::new();
    local.open_known(
        "data:text/html,<title>driven</title>".into(),
        Profile::new("agent").unwrap(),
        page,
    );
    let Notice::Target { target, .. } = daemon.notice() else {
        panic!("the host didn't say which page opened");
    };
    assert_eq!(daemon.evaluate(&target, "6 * 7"), json!(42));
    let asked = remote.within(Duration::from_secs(1), |event| {
        matches!(event, Event::RelayWanted).then_some(())
    });
    assert_eq!(asked, None);
}
