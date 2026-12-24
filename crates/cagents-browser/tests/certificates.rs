//! A development server whose certificate no one vouches for, opened for real:
//! the person can let it stand, for that server and that certificate alone,
//! and an agent can't.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};

use cagents_browser::{
    agent,
    protocol::{CertificateProblem, Dialog, DialogKind, Event, PaneId, Request},
};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use support::{Host, PANE};

/// Self-signed, for `localhost`, `*.localhost` and 127.0.0.1.
const FIRST: Certificate = Certificate {
    certificate: include_bytes!("certificates/first.crt"),
    key: include_bytes!("certificates/first.key"),
};
/// As [`FIRST`], with another key.
const SECOND: Certificate = Certificate {
    certificate: include_bytes!("certificates/second.crt"),
    key: include_bytes!("certificates/second.key"),
};

#[derive(Clone, Copy)]
struct Certificate {
    certificate: &'static [u8],
    key: &'static [u8],
}

impl Certificate {
    fn config(self) -> Arc<ServerConfig> {
        let certificate = CertificateDer::from(self.certificate);
        let key = PrivatePkcs8KeyDer::from(self.key);
        Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![certificate], key.into())
                .unwrap(),
        )
    }
}

struct Server {
    port: u16,
    config: Arc<Mutex<Arc<ServerConfig>>>,
}

impl Server {
    /// It closes each connection once it has answered.
    fn start(
        certificate: Certificate,
        page: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::serve(certificate, false, page)
    }

    /// It keeps connections open for as long as it has the certificate they
    /// were opened with, as a server does until it is started again.
    fn keeping(
        certificate: Certificate,
        page: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::serve(certificate, true, page)
    }

    fn serve(
        certificate: Certificate,
        keeps: bool,
        page: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Arc::new(Mutex::new(certificate.config()));
        let (configs, page) = (config.clone(), Arc::new(page));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let config = configs.lock().unwrap().clone();
                let (configs, page) = (configs.clone(), page.clone());
                std::thread::spawn(move || {
                    let connection = ServerConnection::new(config.clone()).unwrap();
                    let stream = StreamOwned::new(connection, stream);
                    if keeps {
                        let stay = || Arc::ptr_eq(&config, &configs.lock().unwrap());
                        support::answer_each(stream, &*page, &stay);
                    } else {
                        support::answer(stream, &*page);
                    }
                });
            }
        });
        Self { port, config }
    }

    fn change(&self, certificate: Certificate) {
        *self.config.lock().unwrap() = certificate.config();
    }

    fn url(&self) -> String {
        format!("https://localhost:{}/", self.port)
    }
}

fn titled(title: &'static str) -> impl Fn(&str) -> String + Send + Sync {
    move |_| format!("<title>{title}</title>")
}

fn asked(host: &Host, server: &Server) -> Dialog {
    let dialog = host.until(|event| match event {
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => Some(dialog.clone()),
        Event::Title {
            title: Some(title), ..
        } if title == "secret" => panic!("it opened unasked"),
        _ => None,
    });
    assert_eq!(
        dialog.origin.as_deref(),
        Some(server.url().trim_end_matches('/'))
    );
    dialog
}

fn answer(host: &Host, dialog: &Dialog, accept: bool) {
    host.send(Request::AnswerDialog {
        pane: PANE,
        id: dialog.id,
        accept,
        text: None,
        silence: false,
    });
}

/// Waits for `title`, with nothing asked meanwhile, and says whether the page
/// was marked as unverified.
fn opened(host: &Host, title: &str) -> bool {
    let mut marked = false;
    host.until(|event| match event {
        Event::Document { unverified, .. } => {
            marked = *unverified;
            None
        }
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => panic!("it asked {dialog:?}"),
        Event::Title {
            title: Some(now), ..
        } if now == title => Some(()),
        _ => None,
    });
    marked
}

fn go(host: &Host, url: String) {
    host.send(Request::Navigate {
        pane: PANE,
        url,
        fresh: false,
    });
}

fn reload(host: &Host) {
    host.send(Request::Reload {
        pane: PANE,
        fresh: false,
        past_cache: true,
    });
}

const CHANGED: DialogKind = DialogKind::Certificate {
    problem: CertificateProblem::Issuer,
    changed: true,
};
const UNKNOWN: DialogKind = DialogKind::Certificate {
    problem: CertificateProblem::Issuer,
    changed: false,
};

#[test]
fn the_person_lets_one_server_and_certificate_stand() {
    let server = Server::start(FIRST, titled("secret"));
    let mut host = Host::start("certificate");
    host.open(server.url(), None);

    // Refused, it doesn't open, and is asked about again.
    let first = asked(&host, &server);
    assert_eq!(first.kind, UNKNOWN);
    answer(&host, &first, false);
    host.until(|event| matches!(event, Event::Loading { loading: false, .. }).then_some(()));
    reload(&host);
    let again = asked(&host, &server);
    answer(&host, &again, true);
    assert!(opened(&host, "secret"));

    // Allowed, it isn't asked about again, and stays marked.
    go(&host, "data:text/html,<title>elsewhere</title>".into());
    assert!(!opened(&host, "elsewhere"));
    go(&host, server.url());
    assert!(opened(&host, "secret"));

    // Another certificate is.
    server.change(SECOND);
    reload(&host);
    let changed = asked(&host, &server);
    assert_eq!(changed.kind, CHANGED);
    // Refused, it is still said to have changed.
    answer(&host, &changed, false);
    host.until(|event| matches!(event, Event::Loading { loading: false, .. }).then_some(()));
    go(&host, server.url());
    let changed = asked(&host, &server);
    assert_eq!(changed.kind, CHANGED);
    answer(&host, &changed, true);
    assert!(opened(&host, "secret"));

    // And everything is once the window has gone.
    host.restart();
    host.open(server.url(), None);
    assert_eq!(asked(&host, &server).kind, UNKNOWN);
}

#[test]
fn another_port_with_the_same_certificate_is_asked_about() {
    let other = Server::start(FIRST, titled("secret"));
    let port = other.port;
    let server = Server::start(FIRST, move |path| {
        if path != "/" {
            return "own".into();
        }
        format!(
            "<title>asking</title><iframe src='https://localhost:{port}/'></iframe><script>\
             const get = url => fetch(url, {{cache: 'no-store'}}).then(() => 'read', () => 'refused');\
             Promise.all([get('/own'), get('https://localhost:{port}/')])\
               .then(both => {{ document.title = both.join(' '); }});\
             </script>"
        )
    });
    let host = Host::start("certificate-port");
    host.open(server.url(), None);
    answer(&host, &asked(&host, &server), true);
    // What its page loads from there is refused, unasked.
    assert!(opened(&host, "read refused"));
    go(&host, other.url());
    let dialog = asked(&host, &other);
    assert_eq!(dialog.kind, UNKNOWN);
    answer(&host, &dialog, true);
    assert!(opened(&host, "secret"));
    // The first server's still stands.
    go(&host, server.url());
    assert!(opened(&host, "read read"));
}

#[test]
fn a_changed_certificate_is_asked_about_at_each_port() {
    let servers = [(); 2].map(|()| Server::keeping(FIRST, titled("secret")));
    let host = Host::start("certificate-changed");
    host.open(servers[0].url(), None);
    answer(&host, &asked(&host, &servers[0]), true);
    assert!(opened(&host, "secret"));
    go(&host, servers[1].url());
    answer(&host, &asked(&host, &servers[1]), true);
    assert!(opened(&host, "secret"));

    // The connections they had were for the first certificate.
    for server in &servers {
        server.change(SECOND);
    }
    for server in &servers {
        go(&host, server.url());
        let dialog = asked(&host, server);
        assert_eq!(dialog.kind, CHANGED);
        answer(&host, &dialog, true);
        assert!(opened(&host, "secret"));
    }
}

/// A page can have a connection opened to a port the person was never asked
/// about, which has the certificate they let stand for the page's own.
#[test]
fn a_connection_opened_ahead_doesnt_open_a_page_unasked() {
    let other = Server::keeping(FIRST, titled("secret"));
    let port = other.port;
    let server = Server::keeping(FIRST, move |_| {
        format!("<title>ahead</title><link rel=preconnect href='https://localhost:{port}/'>")
    });
    let host = Host::start("certificate-ahead");
    host.open(server.url(), None);
    answer(&host, &asked(&host, &server), true);
    assert!(opened(&host, "ahead"));
    // Time for the connection, which nothing reports.
    std::thread::sleep(Duration::from_secs(1));
    go(&host, other.url());
    let mut slipped = false;
    let dialog = host.until(|event| match event {
        Event::Document { unverified, .. } => {
            assert!(unverified, "it opened unmarked");
            slipped = true;
            None
        }
        Event::Dialog {
            dialog: Some(dialog),
            ..
        } => Some(dialog.clone()),
        _ => None,
    });
    assert!(slipped, "no connection was opened ahead");
    assert_eq!(dialog.kind, UNKNOWN);
    answer(&host, &dialog, true);
    assert!(opened(&host, "secret"));
}

#[test]
fn going_elsewhere_ends_the_question() {
    let server = Server::start(FIRST, titled("secret"));
    let host = Host::start("certificate-gone");
    host.open(server.url(), None);
    let left = asked(&host, &server);
    host.send(Request::Stop { pane: PANE });
    host.until(|event| matches!(event, Event::Dialog { dialog: None, .. }).then_some(()));
    // Too late.
    answer(&host, &left, true);
    go(&host, server.url());
    asked(&host, &server);
    go(&host, "data:text/html,<title>elsewhere</title>".into());
    host.until(|event| matches!(event, Event::Dialog { dialog: None, .. }).then_some(()));
    assert!(!opened(&host, "elsewhere"));
}

#[test]
fn an_agent_neither_asks_nor_inherits_the_persons_answer() {
    let server = Server::start(FIRST, titled("secret"));
    let host = Host::start("certificate-agent");
    host.open(server.url(), None);
    answer(&host, &asked(&host, &server), true);
    assert!(opened(&host, "secret"));

    let profile = agent::Profile::new("0b8f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    let agents = PaneId(PANE.0 + 1);
    host.open_in(agents, server.url(), Some(profile));
    let reached = host.within(Duration::from_secs(5), |event| match event {
        Event::Dialog {
            dialog: Some(_), ..
        } => Some("asked"),
        Event::Title {
            pane,
            title: Some(title),
        } if *pane == agents && title == "secret" => Some("opened"),
        _ => None,
    });
    assert_eq!(reached, None);
}
