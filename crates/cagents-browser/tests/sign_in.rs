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
    time::Duration,
};

use cagents_browser::{
    agent,
    protocol::{Dialog, DialogKind, DownloadDecision, DownloadState, Event, PaneId, Request},
};
use support::{Host, PANE};

/// `ada:engine`, as a browser sends it.
const ADA: &str = "Basic YWRhOmVuZ2luZQ==";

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
                let (status, page) = match path {
                    "/" => (
                        "200 OK",
                        "<title>open</title><img src='/private/image'><iframe src='/private/frame'>\
                         </iframe><script>fetch('/private/data')\
                         .then(answer => { document.title = `part ${answer.status}`; });</script>",
                    ),
                    "/plain" => ("200 OK", "<title>plain</title>"),
                    "/favicon.ico" => ("404 Not Found", ""),
                    _ if !known => (
                        "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"cagents says hello\"",
                        "<title>denied</title>",
                    ),
                    "/private/data" => ("200 OK", ""),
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

/// What a server asks over the server's own page, or over none.
const fn asks(refused: bool) -> DialogKind {
    DialogKind::SignIn {
        encrypted: false,
        refused,
        elsewhere: false,
    }
}

/// What a server asks first over another's page.
const ASKS_ELSEWHERE: DialogKind = DialogKind::SignIn {
    encrypted: false,
    refused: false,
    elsewhere: true,
};

#[test]
fn the_person_signs_in_for_as_long_as_they_stay() {
    let base = serve();
    let private = format!("{base}/private/");
    let host = Host::start("sign-in");
    host.open(private.clone(), None);
    let first = asked(&host);
    assert_eq!(first.kind, asks(false));
    assert_eq!(first.origin.as_ref(), Some(&base));
    // The server's own words aren't passed on as the browser's.
    assert_eq!(first.message, "");
    sign_in(&host, &first, "wrong");
    let again = asked(&host);
    assert_eq!(again.kind, asks(true));
    // Cancelled, the server's own page shows.
    host.send(Request::AnswerDialog {
        pane: PANE,
        id: again.id,
        accept: false,
        text: None,
        silence: false,
    });
    opened(&host, "denied");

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
    assert_eq!(asked(&host).kind, ASKS_ELSEWHERE);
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
    assert_eq!(dialog.kind, ASKS_ELSEWHERE);
    sign_in(&host, &dialog, "engine");
    opened(&host, "inside 200");
    go(&host, format!("{first}/private/"));
    assert_eq!(asked(&host).kind, ASKS_ELSEWHERE);
}

/// The page before still shows, and could go on using what was given for it.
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
    assert_eq!(asked(&host).kind, ASKS_ELSEWHERE);
}

#[test]
fn a_sign_in_is_forgotten_when_its_pane_closes() {
    const BESIDE: PaneId = PaneId(PANE.0 + 1);
    let base = serve();
    let host = Host::start("sign-in-closed");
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

/// It is asked for by the address the person is going to, but isn't the page.
#[test]
fn a_part_at_the_address_being_opened_doesnt_ask() {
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
    // Nor can the page be told from it, until it is opened from another.
    opened(&host, "denied");
    go(&host, format!("{base}/plain"));
    opened(&host, "plain");
    go(&host, late);
    assert_eq!(asked(&host).kind, ASKS_ELSEWHERE);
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
