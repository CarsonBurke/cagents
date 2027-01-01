//! Imported sign-ins, run for real in the pane host: they land in the
//! person's profile, Chromium refuses what it would refuse from a site, and a
//! Lax or Strict login, persistent or for the session, is still sent after
//! the host restarts. The offer to import is made once.
//!
//! It needs the CEF runtime the build linked, and no display: the host runs
//! headless, with no GPU, so its pane loads the page and paints nothing.

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::{
        fd::{AsFd, AsRawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use cagents_browser::{
    cookies::{self, Cookie, SameSite},
    protocol::{self as wire, Event, ImportOffer, ImportOutcome, PaneId, Request, Size},
    transport::{self, Channel},
};
use zeroize::Zeroizing;

struct Host {
    channel: Channel,
    child: Child,
    output: std::path::PathBuf,
}

impl Host {
    fn start(profile: &Path) -> Self {
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs = transport::above_stdio(theirs.into()).unwrap();
        let number = theirs.as_raw_fd();
        let output = profile.with_extension("stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", profile)
            .env(wire::HEADLESS_ENV, "1")
            .env_remove(wire::ROLE_ENV)
            .env_remove(wire::DEVTOOLS_ENV)
            // No session bus: the person's keyring is never asked, and the
            // profile keeps Chromium's built-in key.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdin(Stdio::null())
            .stderr(std::fs::File::create(&output).unwrap())
            .process_group(0);
        // SAFETY: only clears close-on-exec on the inherited socket.
        unsafe {
            command.pre_exec(move || {
                let fd = std::os::fd::BorrowedFd::borrow_raw(number);
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        let child = command.spawn().expect("start the pane host");
        drop(theirs);
        let host = Self {
            channel: ours,
            child,
            output,
        };
        host.send(&Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            // Frames, which nothing here looks at, in shared memory.
            display: None,
            relays: false,
        });
        match host.next(Duration::from_secs(30)) {
            Event::Ready { protocol, .. } => assert_eq!(protocol, wire::PROTOCOL_VERSION),
            other => panic!("expected Ready, got {other:?}"),
        }
        host
    }

    fn send(&self, request: &Request) {
        self.channel.send(request, &[]).unwrap();
    }

    fn next(&self, within: Duration) -> Event {
        let deadline = Instant::now() + within;
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => return received.message,
                Ok(None) => panic!("the pane host closed its socket: {}", self.stderr()),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("reading the pane host: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "the pane host didn't answer: {}",
                self.stderr()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The events up to the answer to a ping, which follows everything the
    /// host sent before it.
    fn until_pong(&self) -> Vec<Event> {
        self.send(&Request::Ping { serial: 9 });
        let mut events = Vec::new();
        loop {
            match self.next(Duration::from_secs(30)) {
                Event::Pong { serial: 9 } => return events,
                event => events.push(event),
            }
        }
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.output).unwrap_or_default()
    }

    fn stop(mut self) -> String {
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().ok().flatten().is_none() {
            assert!(Instant::now() < deadline, "the pane host didn't stop");
            std::thread::sleep(Duration::from_millis(50));
        }
        self.stderr()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.channel.shutdown();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

const SECRET: &str = "s3cret-sign-in-value";

fn cookie(name: &str, value: &str, same_site: SameSite, expires: Option<i64>) -> Cookie {
    Cookie {
        host: "127.0.0.1".into(),
        value: Zeroizing::new(value.into()),
        ..many("unused", name, same_site, expires)
    }
}

/// Cookie `name` of the site `{site}.test`.
fn many(site: &str, name: &str, same_site: SameSite, expires: Option<i64>) -> Cookie {
    Cookie {
        host: format!("{site}.test"),
        domain: false,
        path: "/".into(),
        name: name.into(),
        value: Zeroizing::new(name.into()),
        secure: false,
        http_only: true,
        same_site,
        expires,
    }
}

impl Host {
    /// Opens the person's page at `url`.
    fn open(&self, url: String) {
        self.send(&Request::Open {
            pane: PaneId(1),
            url,
            size: Size::new(800, 600),
            scale: 1.0,
            hidden: false,
            covered: false,
            focused: true,
            profile: None,
            browser: None,
            driven: false,
            software: true,
            scroll: None,
        });
    }

    fn import(&self, job: u64, cookies: &[Cookie]) {
        let fd = cookies::attachment(cookies).unwrap();
        self.channel
            .send(&Request::ImportCookies { job }, &[fd.as_fd()])
            .unwrap();
    }

    fn imported(&self, job: u64) -> ImportOutcome {
        match self.next(Duration::from_secs(60)) {
            Event::CookiesImported {
                job: answered,
                outcome,
            } if answered == job => outcome,
            other => panic!("expected import {job}'s answer, got {other:?}"),
        }
    }
}

/// Answers a request on `stream`, sending its `Cookie` header.
fn answer(mut stream: std::net::TcpStream, sender: &mpsc::Sender<String>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if !reader.read_line(&mut line).is_ok_and(|read| read > 2) {
        return;
    }
    line.clear();
    let mut cookie = String::new();
    while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
        if let Some((name, value)) = line.trim_end().split_once(':')
            && name.eq_ignore_ascii_case("cookie")
        {
            cookie = value.trim().to_owned();
        }
        line.clear();
    }
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
    );
    let _ = sender.send(cookie);
}

/// The `Cookie` header of each request the server is sent.
fn serve(listener: TcpListener) -> mpsc::Receiver<String> {
    let (sender, headers) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let sender = sender.clone();
            // Each on its own, as Chromium may open a connection it never
            // sends on.
            std::thread::spawn(move || answer(stream, &sender));
        }
    });
    headers
}

#[test]
fn a_lax_or_strict_login_survives_a_restart_and_the_offer_is_made_once() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path().join("profile");
    let in_a_year = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 365 * 24 * 3600;

    let host = Host::start(&profile);
    assert_eq!(host.until_pong(), [], "no page is open to offer it over");
    let imported = [
        cookie("strict", SECRET, SameSite::Strict, Some(in_a_year)),
        cookie("lax", "lax-value", SameSite::Lax, Some(in_a_year)),
        cookie("session", "session-value", SameSite::Lax, None),
        // A `__Host-` cookie must be Secure; Chromium refuses it.
        cookie("__Host-refused", "x", SameSite::Lax, Some(in_a_year)),
    ];
    host.import(1, &imported);
    assert_eq!(
        host.imported(1),
        ImportOutcome::Imported {
            accepted: 3,
            skipped: 1,
            sites: 1,
            cancelled: false,
        }
    );

    // More than a chunk, over sites the page below never sends to.
    let spread = |sites: usize, count: usize, prefix: &str| {
        (0..count)
            .map(|n| {
                many(
                    &format!("{prefix}{}", n % sites),
                    &format!("{prefix}{n}"),
                    SameSite::Lax,
                    Some(in_a_year),
                )
            })
            .collect::<Vec<_>>()
    };
    host.import(2, &spread(6, 600, "chunked"));
    assert_eq!(
        host.imported(2),
        ImportOutcome::Imported {
            accepted: 600,
            skipped: 0,
            sites: 6,
            cancelled: false,
        }
    );
    // Cancelled straight away: answered with what was set by then, unless
    // it had all been set.
    host.import(3, &spread(20, 2000, "cancelled"));
    host.send(&Request::CancelImport { job: 3 });
    match host.imported(3) {
        ImportOutcome::Imported {
            accepted,
            skipped: 0,
            cancelled: true,
            ..
        } => assert!(accepted < 2000, "{accepted} imported"),
        ImportOutcome::Imported {
            accepted: 2000,
            cancelled: false,
            ..
        } => {}
        other => panic!("unexpected answer to a cancelled import: {other:?}"),
    }
    // The cancelled import's late answers don't count toward the next.
    host.import(4, &spread(2, 10, "after"));
    assert_eq!(
        host.imported(4),
        ImportOutcome::Imported {
            accepted: 10,
            skipped: 0,
            sites: 2,
            cancelled: false,
        }
    );
    host.open("about:blank".into());
    let offered = loop {
        if let Event::OfferImport { reason } = host.next(Duration::from_secs(30)) {
            break reason;
        }
    };
    assert_eq!(offered, ImportOffer::New);
    host.send(&Request::ImportOffered);
    let first = host.stop();

    // The next launch reads them from disk, and doesn't offer again.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let headers = serve(listener);
    let host = Host::start(&profile);
    host.open(format!("http://127.0.0.1:{port}/account"));
    let sent = headers
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("the page wasn't requested: {}", host.stderr()));
    let again = host.until_pong();
    assert!(
        !again
            .iter()
            .any(|event| matches!(event, Event::OfferImport { .. })),
        "{again:?}"
    );
    let mut sent: Vec<_> = sent.split("; ").collect();
    sent.sort_unstable();
    assert_eq!(
        sent,
        [
            "lax=lax-value",
            "session=session-value",
            &format!("strict={SECRET}")
        ]
    );
    let second = host.stop();
    for output in [first, second] {
        assert!(!output.contains(SECRET), "a value was logged: {output}");
    }
    let log = std::fs::read_to_string(profile.join("cef.log")).unwrap_or_default();
    assert!(!log.contains(SECRET), "a value reached CEF's log");
}
