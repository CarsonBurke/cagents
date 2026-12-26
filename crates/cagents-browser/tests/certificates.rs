//! A development server whose certificate no one vouches for, opened for real:
//! the person can let it stand, for that server and that certificate alone,
//! and an agent can't.
//!
//! It needs the CEF runtime the build linked, and no display.

#[allow(dead_code, reason = "each test uses part of the shared support")]
mod support;

use std::{
    collections::{HashMap, HashSet},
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
        Event::Document { pane: PANE, .. } => panic!("it opened unasked"),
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

/// What two panes show, as their events come in any order.
struct Panes<'a> {
    host: &'a Host,
    asked: HashMap<PaneId, Dialog>,
    /// Those whose page can't load more.
    cut_off: HashSet<PaneId>,
    /// Those that opened a page since [`Panes::turn_to`], and whether each of
    /// them was marked as unverified.
    opened: HashMap<PaneId, bool>,
    titles: HashMap<PaneId, String>,
    /// Those that load something still.
    loading: HashSet<PaneId>,
}

impl<'a> Panes<'a> {
    fn new(host: &'a Host) -> Self {
        Self {
            host,
            asked: HashMap::new(),
            cut_off: HashSet::new(),
            opened: HashMap::new(),
            titles: HashMap::new(),
            loading: HashSet::new(),
        }
    }

    /// Waits until `wanted`, unless it is so already.
    fn until(&mut self, wanted: impl Fn(&Self) -> bool) {
        if wanted(self) {
            return;
        }
        self.host.until(|event| {
            match event {
                Event::Dialog { pane, dialog } => {
                    match dialog {
                        Some(dialog) => self.asked.insert(*pane, dialog.clone()),
                        None => self.asked.remove(pane),
                    };
                }
                Event::CutOff { pane, cut_off } => {
                    if *cut_off {
                        self.cut_off.insert(*pane);
                    } else {
                        self.cut_off.remove(pane);
                    }
                }
                Event::Document {
                    pane, unverified, ..
                } => {
                    self.cut_off.remove(pane);
                    self.titles.remove(pane);
                    let marked = self.opened.entry(*pane).or_insert(true);
                    *marked &= *unverified;
                }
                Event::Loading { pane, loading } => {
                    if *loading {
                        self.loading.insert(*pane);
                    } else {
                        self.loading.remove(pane);
                    }
                }
                Event::Title {
                    pane,
                    title: Some(title),
                } => {
                    self.titles.insert(*pane, title.clone());
                }
                _ => {}
            }
            wanted(self).then_some(())
        });
    }

    /// Sends what has `pane` load a page.
    fn turn_to(&mut self, pane: PaneId, request: Request) {
        self.opened.remove(&pane);
        self.titles.remove(&pane);
        self.host.send(request);
    }

    fn answer(&mut self, pane: PaneId, accept: bool) {
        let id = self.asked.remove(&pane).unwrap().id;
        let answer = Request::AnswerDialog {
            pane,
            id,
            accept,
            text: None,
            silence: false,
        };
        self.turn_to(pane, answer);
    }

    fn reload(&mut self, pane: PaneId) {
        let reload = Request::Reload {
            pane,
            fresh: false,
            past_cache: false,
        };
        self.turn_to(pane, reload);
    }

    /// Waits until `pane` asks about its server's certificate.
    fn asks(&mut self, pane: PaneId) {
        self.until(|panes| panes.asked.contains_key(&pane));
        assert_eq!(self.asked[&pane].kind, UNKNOWN);
    }

    /// Waits until `pane` has opened all of the page titled `title`, marked as
    /// unverified, with nothing asked. A page that ends loading once another
    /// goes to its server's name is told then that it is cut off, before the
    /// other asks.
    fn opens(&mut self, pane: PaneId, title: &str) {
        self.until(|panes| {
            assert!(!panes.asked.contains_key(&pane), "{:?}", panes.asked);
            !panes.loading.contains(&pane)
                && panes.titles.get(&pane).is_some_and(|now| now == title)
        });
        assert_eq!(self.opened.get(&pane), Some(&true));
    }
}

/// The other server's certificate takes the name, for which Chromium has room
/// for one. The page says so, and is asked about again once it is reloaded.
#[test]
fn a_page_another_servers_certificate_cuts_off_says_so() {
    const OTHER: PaneId = PaneId(PANE.0 + 1);
    let server = Server::keeping(FIRST, |_| {
        "<title>first</title><script>onkeydown = event => {\
         document.title = 'typed ' + event.key; }</script>"
            .into()
    });
    let other = Server::keeping(SECOND, titled("second"));
    let host = Host::start("certificate-cut-off");
    let mut panes = Panes::new(&host);
    host.open(server.url(), None);
    panes.asks(PANE);
    panes.answer(PANE, true);
    panes.opens(PANE, "first");
    host.open_in(OTHER, other.url(), None);
    panes.asks(OTHER);
    assert!(panes.cut_off.is_empty());
    panes.answer(OTHER, true);
    panes.opens(OTHER, "second");
    panes.until(|panes| panes.cut_off.contains(&PANE));

    // It waits on nothing meanwhile.
    host.send(Request::SetFocus {
        pane: PANE,
        focused: true,
    });
    for pressed in [true, false] {
        host.send(Request::Key {
            pane: PANE,
            pressed,
            key: "x".into(),
            code: "KeyX".into(),
            location: Default::default(),
            modifiers: Default::default(),
            repeat: false,
        });
    }
    panes.until(|panes| panes.titles[&PANE] == "typed x");

    // Gone to by its address, it asks again over a new connection. Where
    // Chromium still has the old one, it opens over that first, marked.
    let again = Request::Navigate {
        pane: PANE,
        url: server.url(),
        fresh: false,
    };
    panes.turn_to(PANE, again);
    panes.asks(PANE);
    assert_ne!(panes.opened.get(&PANE), Some(&false));
    panes.answer(PANE, true);
    panes.opens(PANE, "first");

    // That cut off the other. Reloaded, it asks without opening first.
    panes.until(|panes| panes.cut_off.contains(&OTHER));
    panes.reload(OTHER);
    panes.asks(OTHER);
    assert_eq!(panes.opened.get(&OTHER), None);
    // Refused, it takes no name, though Chromium's record is gone.
    panes.answer(OTHER, false);
    panes.until(|panes| panes.cut_off.contains(&PANE));
    // What the person let stand still does, so it isn't asked about.
    panes.reload(PANE);
    panes.opens(PANE, "first");
    assert!(!panes.cut_off.contains(&PANE));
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
    const AGENTS: PaneId = PaneId(PANE.0 + 1);
    let server = Server::start(FIRST, titled("secret"));
    let plain = support::serve(|_| "<title>plain</title>".into());
    let host = Host::start("certificate-agent");
    // Whether it comes to a page titled `title`, or has the person asked.
    let reaches = |url: &str, title: &str| {
        host.send(Request::Navigate {
            pane: AGENTS,
            url: url.into(),
            fresh: false,
        });
        host.within(Duration::from_secs(3), |event| match event {
            Event::Dialog {
                dialog: Some(_), ..
            } => Some("asked"),
            Event::Title {
                pane: AGENTS,
                title: Some(now),
            } if now == title => Some("opened"),
            _ => None,
        })
    };
    let profile = agent::Profile::new("0b8f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    host.open_in(AGENTS, "about:blank".into(), Some(profile));
    assert_eq!(reaches(&server.url(), "secret"), None);

    host.open(server.url(), None);
    answer(&host, &asked(&host, &server), true);
    assert!(opened(&host, "secret"));

    // However often it tries, as a refusal can have Chromium forget what kept
    // the answer from it. It does open other pages.
    for _ in 0..2 {
        assert_eq!(reaches(&server.url(), "secret"), None);
        assert_eq!(reaches(&plain, "plain"), Some("opened"));
    }

    // Nor does a profile that is new since.
    let later = agent::Profile::new("1c9f3a525f0c4a8e9d7e2c1f6a3b4d5e").unwrap();
    let pane = PaneId(AGENTS.0 + 1);
    host.open_in(pane, server.url(), Some(later));
    let opened = host.within(Duration::from_secs(3), |event| match event {
        Event::Title {
            pane: of,
            title: Some(title),
        } if *of == pane && title == "secret" => Some(()),
        _ => None,
    });
    assert_eq!(opened, None);
}
