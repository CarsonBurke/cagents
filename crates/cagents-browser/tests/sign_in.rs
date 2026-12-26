//! A server that asks who the person is by HTTP's own means, opened for real:
//! they are asked for the page they open and nothing else, what they answer
//! is forgotten once they leave, and an agent isn't asked.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use cagents_browser::{
    agent,
    protocol::{Dialog, DialogKind, DownloadDecision, DownloadState, Event, PaneId, Request},
};
use support::{Host, PANE};

/// `ada:engine`, as a browser sends it.
const ADA: &str = "Basic YWRhOmVuZ2luZQ==";

/// A server hung up on who was signed in, at `/private/cut`.
static HUNG_UP: AtomicBool = AtomicBool::new(false);

/// Asks for `ada:engine` under `/private`, whose page says what it could read
/// there itself; the page at `/` holds parts that ask. A page that is opened at
/// `/private/late` is kept waiting, though a part of one isn't.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut asked = String::new();
                let _ = reader.read_line(&mut asked);
                let mut known = false;
                let mut opens = false;
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
                    known |= line.split_once(':').is_some_and(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization") && value.trim() == ADA
                    });
                    opens |= line.to_ascii_lowercase().trim() == "sec-fetch-dest: document";
                    line.clear();
                }
                let path = asked.split_whitespace().nth(1).unwrap_or("/");
                if path == "/private/late" && opens && !known {
                    std::thread::sleep(Duration::from_secs(2));
                }
                if path == "/private/cut" && known {
                    HUNG_UP.store(true, Ordering::SeqCst);
                    return;
                }
                let (status, page) = match path {
                    "/" => (
                        "200 OK",
                        "<title>open</title><img src='/private/image'><iframe src='/private/frame'>\
                         </iframe><script>fetch('/private/data')\
                         .then(answer => { document.title = `part ${answer.status}`; });</script>",
                    ),
                    "/plain" => ("200 OK", "<title>plain</title>"),
                    "/favicon.ico" => ("404 Not Found", ""),
                    "/other" => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"other\"",
                        "<title>other</title>",
                    ),
                    "/broken" => ("500 Internal Server Error", ""),
                    // Asks where it is a part, and has no page to open.
                    "/part" if opens => ("500 Internal Server Error", ""),
                    "/part" => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"part\"",
                        "",
                    ),
                    "/holds" => (
                        "200 OK",
                        "<title>holds</title><script>fetch('/part')\
                         .then(answer => { document.title = `held ${answer.status}`; });</script>",
                    ),
                    "/leads" => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"leads\"",
                        "<title>leads</title><script>setTimeout(() => { location = '/broken'; }, 1500)\
                         </script>",
                    ),
                    // Refuses whoever answers, and asks nothing more.
                    "/closed" if known => ("401 Unauthorized", "<title>closed</title>"),
                    "/closed" => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"closed\"",
                        "<title>asks</title>",
                    ),
                    "/private/bare" if !known => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"cagents says hello\"",
                        "",
                    ),
                    _ if !known => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"cagents says hello\"",
                        "<title>denied</title>",
                    ),
                    "/private/data" => ("200 OK", ""),
                    "/private/broken" => ("500 Internal Server Error", ""),
                    "/private/file" => (
                        "200 OK\r\nContent-Disposition: attachment; filename=\"a.bin\"",
                        "a file",
                    ),
                    _ => (
                        "200 OK",
                        "<title>inside</title><script>fetch('/private/data')\
                         .then(answer => { document.title = `inside ${answer.status}`; });</script>",
                    ),
                };
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nCache-Control: no-store\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
            });
        }
    });
    base
}

fn asked(host: &Host) -> Dialog {
    host.until(|event| match event {
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => Some(dialog.clone()),
        _ => None,
    })
}

/// Waits for `title`, with nothing asked meanwhile.
fn opened(host: &Host, title: &str) {
    host.until(|event| match event {
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => panic!("it asked {dialog:?}"),
        Event::Title {
            title: Some(now), ..
        } if now == title => Some(()),
        _ => None,
    });
}

fn sign_in(host: &Host, dialog: &Dialog, password: &str) {
    host.send(Request::SignIn {
        pane: PANE,
        id: dialog.id,
        name: String::from("ada").into(),
        password: password.to_owned().into(),
    });
}

fn go(host: &Host, url: String) {
    host.send(Request::Navigate {
        pane: PANE,
        url,
        fresh: false,
    });
}

const fn asks(refused: bool) -> DialogKind {
    DialogKind::SignIn {
        encrypted: false,
        refused,
    }
}

#[test]
fn the_person_signs_in_for_as_long_as_they_stay() {
    let base = serve();
    let private = format!("{base}/private/");
    let host = Host::start("sign-in");
    host.open(private.clone(), None);
    // What the server says to someone it doesn't know shows beneath.
    opened(&host, "denied");
    let first = asked(&host);
    assert_eq!(first.kind, asks(false));
    assert_eq!(first.origin.as_ref(), Some(&base));
    // The server's own words aren't passed on as the browser's.
    assert_eq!(first.message, "");
    sign_in(&host, &first, "wrong");
    let again = asked(&host);
    assert_eq!(again.kind, asks(true));
    // Cancelled, the server's own page stays, and opening it again asks.
    host.send(Request::AnswerDialog {
        pane: PANE,
        id: again.id,
        accept: false,
        text: None,
        silence: false,
    });

    go(&host, private.clone());
    let dialog = asked(&host);
    assert_eq!(dialog.kind, asks(false));
    sign_in(&host, &dialog, "engine");
    opened(&host, "inside 200");
    go(&host, format!("{private}more"));
    opened(&host, "inside 200");

    go(&host, "data:text/html,<title>elsewhere</title>".into());
    opened(&host, "elsewhere");
    go(&host, private);
    assert_eq!(asked(&host).kind, asks(false));
}

#[test]
fn signing_in_to_one_server_forgets_another() {
    let (first, second) = (serve(), serve());
    let host = Host::start("sign-in-two");
    host.open(format!("{first}/private/"), None);
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
    go(&host, format!("{second}/private/"));
    let dialog = asked(&host);
    assert_eq!(dialog.kind, asks(false));
    sign_in(&host, &dialog, "engine");
    opened(&host, "inside 200");
    go(&host, format!("{first}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

/// Signed in at `/private`, and asked at `/other`, which takes no answer.
fn asked_at_other(host: &Host, base: &str) -> Dialog {
    host.open(format!("{base}/private/"), None);
    sign_in(host, &asked(host), "engine");
    opened(host, "inside 200");
    go(host, format!("{base}/other"));
    let dialog = asked(host);
    assert_eq!(dialog.kind, asks(false));
    dialog
}

#[test]
fn cancelling_forgets_what_was_given() {
    let base = serve();
    let host = Host::start("sign-in-cancelled");
    let dialog = asked_at_other(&host, &base);
    host.send(Request::AnswerDialog {
        pane: PANE,
        id: dialog.id,
        accept: false,
        text: None,
        silence: false,
    });
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

#[test]
fn an_answer_that_is_refused_is_forgotten() {
    let base = serve();
    let host = Host::start("sign-in-refused");
    let dialog = asked_at_other(&host, &base);
    sign_in(&host, &dialog, "engine");
    assert_eq!(asked(&host).kind, asks(true));
    // Neither signed in nor cancelled: going on alone forgets nothing.
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

/// The next question within two seconds.
fn asked_soon(host: &Host) -> Option<DialogKind> {
    host.within(Duration::from_secs(2), |event| match event {
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => Some(dialog.kind.clone()),
        _ => None,
    })
}

#[test]
fn a_sign_in_for_a_page_that_then_fails_is_forgotten() {
    let base = serve();
    let host = Host::start("sign-in-broken");
    host.open(format!("{base}/private/broken"), None);
    sign_in(&host, &asked(&host), "engine");
    assert_eq!(asked_soon(&host), None);
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

/// Chromium tries such a page again by itself, which then asks anew.
#[test]
fn a_sign_in_for_a_page_that_never_comes_is_forgotten() {
    let base = serve();
    let host = Host::start("sign-in-cut");
    host.open(format!("{base}/private/cut"), None);
    sign_in(&host, &asked(&host), "engine");
    let again = asked_soon(&host);
    assert!(HUNG_UP.load(Ordering::SeqCst), "the server got no answer");
    assert!(again.is_none_or(|kind| kind == asks(false)));
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

/// Chromium drops the answer that was refused, but not one given before it.
#[test]
fn a_refusal_that_asks_nothing_more_forgets_an_earlier_answer() {
    let base = serve();
    let host = Host::start("sign-in-closed");
    host.open(format!("{base}/private/"), None);
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
    go(&host, format!("{base}/closed"));
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "closed");
    // Its title comes before it has loaded.
    std::thread::sleep(Duration::from_secs(1));
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

#[test]
fn a_sign_in_ends_with_its_pages_process() {
    let base = serve();
    let host = Host::start("sign-in-page-killed");
    host.open(format!("{base}/private/"), None);
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
    host.kill_pages();
    host.until(|event| matches!(event, Event::Terminated { .. }).then_some(()));
    go(&host, format!("{base}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

/// Killed, as in a crash, the browser has no chance to forget it.
#[test]
fn a_sign_in_ends_with_the_browsers_process() {
    let base = serve();
    let mut host = Host::start("sign-in-killed");
    host.open(format!("{base}/private/"), None);
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
    host.kill();
    host.restart();
    host.open(format!("{base}/private/"), None);
    assert_eq!(asked(&host).kind, asks(false));
}

/// Chromium shows a page of its own for a refusal that has none.
#[test]
fn a_server_that_refuses_with_an_empty_page_asks() {
    let base = serve();
    let host = Host::start("sign-in-bare");
    host.open(format!("{base}/private/bare"), None);
    // Answered while Chromium's page for it still loads, that page's end may
    // take the answer with it.
    let (mut question, mut loading) = (None, true);
    let question = host.until(|event| {
        match event {
            Event::Dialog { dialog, .. } => question.clone_from(dialog),
            Event::Loading { loading: now, .. } => loading = *now,
            _ => {}
        }
        question.clone().filter(|_| !loading)
    });
    sign_in(&host, &question, "engine");
    opened(&host, "inside 200");
}

/// Only a refusal asks, not any page that fails at an address a part of
/// another page was refused at.
#[test]
fn a_page_that_fails_where_a_part_was_refused_doesnt_ask() {
    let base = serve();
    let host = Host::start("sign-in-part");
    host.open(format!("{base}/holds"), None);
    opened(&host, "held 401");
    go(&host, format!("{base}/part"));
    go_on_unasked(&host, &base);
}

/// The question goes with the page that asked, though the one its script
/// leads to fails.
#[test]
fn the_question_goes_when_its_page_leads_to_one_that_fails() {
    let base = serve();
    let host = Host::start("sign-in-leads");
    host.open(format!("{base}/leads"), None);
    asked(&host);
    host.until(|event| matches!(event, Event::Dialog { dialog: None, .. }).then_some(()));
    go_on_unasked(&host, &base);
}

/// Lets the page being opened end, then opens another, with nothing asked.
fn go_on_unasked(host: &Host, base: &str) {
    std::thread::sleep(Duration::from_secs(2));
    go(host, format!("{base}/plain"));
    opened(host, "plain");
}

/// It opens no page that could go on using what was given for it.
#[test]
fn a_sign_in_for_a_download_is_forgotten() {
    let (plain, files) = (serve(), serve());
    let host = Host::start("sign-in-download");
    host.open(format!("{plain}/plain"), None);
    opened(&host, "plain");
    go(&host, format!("{files}/private/file"));
    sign_in(&host, &asked(&host), "engine");
    let id = host.until(|event| match event {
        Event::Download {
            id,
            state: DownloadState::Started { .. },
            ..
        } => Some(*id),
        _ => None,
    });
    host.send(Request::DownloadDecision {
        pane: PANE,
        id,
        decision: DownloadDecision::Cancel,
    });
    go(&host, format!("{files}/private/"));
    assert_eq!(asked(&host).kind, asks(false));
}

#[test]
fn a_sign_in_is_forgotten_when_its_pane_closes() {
    const BESIDE: PaneId = PaneId(PANE.0 + 1);
    let base = serve();
    let host = Host::start("sign-in-pane-closed");
    host.open_in(BESIDE, format!("{base}/plain"), None);
    opened(&host, "plain");
    host.open(format!("{base}/private/"), None);
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
    host.send(Request::Close { pane: PANE });
    host.until(|event| matches!(event, Event::Closed { pane: PANE }).then_some(()));
    host.send(Request::Navigate {
        pane: BESIDE,
        url: format!("{base}/private/"),
        fresh: false,
    });
    assert_eq!(asked(&host).kind, asks(false));
}

/// CEF names only the address that asks, and a part of the page before can be
/// at the one the person is opening.
#[test]
fn only_the_page_itself_asks_at_the_address_being_opened() {
    let base = serve();
    // Another site than the page, so neither waits for the other's answer.
    let late = format!("{}/private/late", base.replace("127.0.0.1", "localhost"));
    let going = late.clone();
    let page = support::serve(move |_| {
        format!(
            "<title>going</title><script>onload = () => {{ location = '{going}';\
             setTimeout(() => fetch('{going}', {{ mode: 'no-cors', credentials: 'include',\
             cache: 'no-store' }}).then(() => {{ document.title = 'part refused'; }}), 300);\
             }}</script>"
        )
    });
    let host = Host::start("sign-in-race");
    host.open(page, None);
    opened(&host, "part refused");
    opened(&host, "denied");
    sign_in(&host, &asked(&host), "engine");
    opened(&host, "inside 200");
}

#[test]
fn nothing_a_page_holds_asks() {
    let base = serve();
    let host = Host::start("sign-in-parts");
    host.open(format!("{base}/"), None);
    opened(&host, "part 401");
    let asked = host.within(Duration::from_secs(2), |event| {
        matches!(
            event,
            Event::Dialog {
                dialog: Some(_),
                ..
            }
        )
        .then_some(())
    });
    assert_eq!(asked, None);
}

#[test]
fn an_agent_isnt_asked() {
    let base = serve();
    let host = Host::start("sign-in-agent");
    let profile = agent::Profile::new("0b8f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    host.open(format!("{base}/private/"), Some(profile));
    opened(&host, "denied");
}

#[test]
fn an_agent_never_gets_what_the_person_gave() {
    const AGENTS: PaneId = PaneId(PANE.0 + 1);
    let base = serve();
    let late = format!("{base}/private/late");
    let host = Host::start("sign-in-inherited");
    // Waits until the agent's page in `pane` is titled `title`, without the
    // server having known it or the person having been asked.
    let reaches = |pane: PaneId, title: &str| {
        host.until(|event| match event {
            Event::Dialog {
                dialog: Some(dialog),
                ..
            } => panic!("it asked {dialog:?}"),
            Event::Title {
                pane: of,
                title: Some(now),
            } if *of == pane => {
                assert!(!now.starts_with("inside"), "the agent is signed in");
                (now == title).then_some(())
            }
            _ => None,
        });
    };
    let agent_goes = |url: String| {
        host.send(Request::Navigate {
            pane: AGENTS,
            url,
            fresh: false,
        });
    };
    let profile = agent::Profile::new("0b8f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    host.open_in(AGENTS, format!("{base}/plain"), Some(profile));
    reaches(AGENTS, "plain");

    // The agent opens the very address the person's answer is for, and its
    // server, which keeps both waiting, asks it first.
    host.open(late.clone(), None);
    let dialog = asked(&host);
    agent_goes(late.clone());
    std::thread::sleep(Duration::from_millis(500));
    sign_in(&host, &dialog, "engine");
    let (mut inside, mut denied) = (false, false);
    host.until(|event| {
        match event {
            Event::Dialog {
                dialog: Some(dialog),
                ..
            } => panic!("it asked {dialog:?}"),
            Event::Title {
                pane: AGENTS,
                title: Some(now),
            } => {
                assert!(!now.starts_with("inside"), "the agent is signed in");
                denied |= now == "denied";
            }
            Event::Title {
                pane: PANE,
                title: Some(now),
            } => inside |= now == "inside 200",
            _ => {}
        }
        (inside && denied).then_some(())
    });

    // Nor once they are signed in, however often it tries.
    for _ in 0..2 {
        agent_goes(format!("{base}/plain"));
        reaches(AGENTS, "plain");
        agent_goes(late.clone());
        reaches(AGENTS, "denied");
    }

    // Nor does a profile that is new since.
    let later = agent::Profile::new("1c9f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    let pane = PaneId(AGENTS.0 + 1);
    host.open_in(pane, late, Some(later));
    reaches(pane, "denied");

    // The person still is.
    go(&host, format!("{base}/private/"));
    opened(&host, "inside 200");
}
