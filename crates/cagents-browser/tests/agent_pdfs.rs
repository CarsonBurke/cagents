//! Agent pane PDF fetches inside the CEF host, run for real against a local
//! server: an agent's signed-in PDF is fetched through `CefURLRequest` in that
//! agent's own request context (carrying its cookies, redirects and user
//! agent), another profile stays signed out, non-PDF and oversized responses
//! fail cleanly with nothing left behind, and cancellation stops a slow fetch.

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cagents_browser::{
    agent::Profile,
    protocol::{self as wire, Event, PaneId, PdfFetchState, Request, Size},
    transport::{self, Channel},
};

const PDF: &[u8] = b"%PDF-1.7\n1 0 obj << /Type /Catalog >> endobj\n%%EOF\n";

fn answer(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    );
    let mut cookie = String::new();
    let mut user_agent = String::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or_default();
        match name.to_ascii_lowercase().as_str() {
            "cookie" => cookie = value.trim().to_owned(),
            "user-agent" => user_agent = value.trim().to_owned(),
            _ => {}
        }
    }
    let pdf = |bytes: &[u8]| {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        response.extend_from_slice(bytes);
        response
    };
    let page = |html: &str, extra: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        )
        .into_bytes()
    };
    let response = match (method.as_str(), path.as_str()) {
        ("GET", "/login") => page(
            "signed in",
            "Set-Cookie: session=secret; Path=/; SameSite=Lax\r\n",
        ),
        ("GET", "/private.pdf") if cookie.contains("session=secret") => pdf(PDF),
        ("GET", "/private.pdf") => {
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
        ("GET", "/ua.pdf") if user_agent.contains("CustomAgent/9.9") => pdf(PDF),
        ("GET", "/ua.pdf") => {
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        }
        ("GET", "/redirect.pdf") => {
            b"HTTP/1.1 302 Found\r\nLocation: /public.pdf\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec()
        }
        ("GET", "/public.pdf") => pdf(PDF),
        ("GET", "/not-a-pdf") => page("<html><body>sign in</body></html>", ""),
        ("GET", "/large.pdf") => {
            let mut body = b"%PDF-1.7\n".to_vec();
            body.extend_from_slice(&vec![b'a'; 8192]);
            pdf(&body)
        }
        ("GET", "/slow.pdf") => {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            if stream.write_all(b"%PDF-1.7\n").is_err() {
                return;
            }
            let chunk = [b'x'; 4096];
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline && stream.write_all(&chunk).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
            return;
        }
        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    };
    let _ = stream.write_all(&response);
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

struct Host {
    channel: Channel,
    child: Child,
    profile: PathBuf,
}

impl Host {
    fn start(name: &str) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-agent-pdfs-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs = transport::above_stdio(theirs.into()).unwrap();
        let number = theirs.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env(wire::FRAMES_ENV, wire::SOFTWARE_FRAMES)
            .env(wire::HEADLESS_ENV, "1")
            .env_remove("WAYLAND_DISPLAY")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove(wire::ROLE_ENV)
            .env_remove(wire::DEVTOOLS_ENV)
            .stdin(Stdio::null())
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
            profile,
        };
        host.send(Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display: None,
            relays: false,
        });
        match host.next(Duration::from_secs(30)) {
            Event::Ready { protocol, .. } => assert_eq!(protocol, wire::PROTOCOL_VERSION),
            other => panic!("expected Ready, got {other:?}"),
        }
        host
    }

    fn open(&self, pane: PaneId, profile: Option<&str>) {
        self.send(Request::Open {
            pane,
            url: "about:blank".into(),
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: true,
            covered: false,
            focused: false,
            profile: profile.map(|key| Profile::new(key).unwrap()),
            browser: None,
            driven: false,
            software: true,
            scroll: None,
        });
    }

    fn send(&self, request: Request) {
        self.channel.send(&request, &[]).unwrap();
    }

    fn next(&self, within: Duration) -> Event {
        let deadline = Instant::now() + within;
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => return received.message,
                Ok(None) => panic!("the pane host closed its socket"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("reading the pane host: {error}"),
            }
            assert!(Instant::now() < deadline, "the pane host didn't answer");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn navigate_and_wait(&self, pane: PaneId, url: &str) {
        self.send(Request::Navigate {
            pane,
            url: url.to_owned(),
            fresh: false,
        });
        let mut arrived = false;
        loop {
            match self.next(Duration::from_secs(30)) {
                Event::Address { pane: p, url: u } if p == pane && u == url => arrived = true,
                Event::Loading {
                    pane: p,
                    loading: false,
                } if p == pane && arrived => break,
                _ => {}
            }
        }
    }

    fn fetch_result(&self, pane: PaneId, job: u64) -> PdfFetchState {
        loop {
            if let Event::PdfFetch {
                pane: p,
                job: j,
                state,
            } = self.next(Duration::from_secs(30))
                && p == pane
                && j == job
            {
                if matches!(state, PdfFetchState::Progress { .. }) {
                    continue;
                }
                return state;
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.channel.shutdown();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

#[test]
fn agent_pdf_fetches_use_the_agent_s_cookies_user_agent_and_limits() {
    let base = serve();
    let host = Host::start("cookies");
    let folder = tempfile::tempdir().unwrap();

    let signed_in = PaneId(1);
    let signed_out = PaneId(2);
    let person = PaneId(3);
    host.open(signed_in, Some("agent-a"));
    host.open(signed_out, Some("agent-b"));
    host.open(person, None);

    // Sign agent-a in, then navigate to its signed-in PDF and verify Event::Pdf.
    host.navigate_and_wait(signed_in, &format!("{base}/login"));
    let private_url = format!("{base}/private.pdf");
    host.send(Request::Navigate {
        pane: signed_in,
        url: private_url.clone(),
        fresh: false,
    });
    let detected_ua = loop {
        if let Event::Pdf {
            pane,
            url,
            content_type,
            user_agent,
        } = host.next(Duration::from_secs(30))
            && pane == signed_in
        {
            assert_eq!(url, private_url);
            assert_eq!(content_type, "application/pdf");
            assert!(!user_agent.is_empty());
            break user_agent;
        }
    };

    // 1. Agent-a fetches the signed-in PDF using its own profile cookies.
    let private_path = folder.path().join("private.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 1,
        url: private_url.clone(),
        user_agent: detected_ua,
        path: private_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    match host.fetch_result(signed_in, 1) {
        PdfFetchState::Done { path, bytes } => {
            assert_eq!(PathBuf::from(path), private_path);
            assert_eq!(bytes as usize, PDF.len());
            assert_eq!(std::fs::read(&private_path).unwrap(), PDF);
        }
        other => panic!("expected Done for signed-in PDF, got {other:?}"),
    }

    // 2. Agent-b (a separate profile without the cookie) is refused and writes nothing.
    let forbidden_path = folder.path().join("forbidden.pdf");
    host.send(Request::FetchPdf {
        pane: signed_out,
        job: 2,
        url: private_url,
        user_agent: String::new(),
        path: forbidden_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    assert!(
        matches!(
            host.fetch_result(signed_out, 2),
            PdfFetchState::Failed { .. }
        ),
        "signed-out profile must not see agent-a's cookie"
    );
    assert!(!forbidden_path.exists());

    // 3. Redirected PDF succeeds.
    let redirect_path = folder.path().join("redirect.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 3,
        url: format!("{base}/redirect.pdf"),
        user_agent: String::new(),
        path: redirect_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    assert!(matches!(
        host.fetch_result(signed_in, 3),
        PdfFetchState::Done { bytes, .. } if bytes as usize == PDF.len()
    ));

    // 4. Custom User-Agent header is forwarded.
    let ua_path = folder.path().join("ua.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 4,
        url: format!("{base}/ua.pdf"),
        user_agent: "CustomAgent/9.9".into(),
        path: ua_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    assert!(matches!(
        host.fetch_result(signed_in, 4),
        PdfFetchState::Done { bytes, .. } if bytes as usize == PDF.len()
    ));

    // 5. HTML masquerading as a PDF is rejected and leaves no file.
    let html_path = folder.path().join("not-a-pdf.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 5,
        url: format!("{base}/not-a-pdf"),
        user_agent: String::new(),
        path: html_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    assert!(matches!(
        host.fetch_result(signed_in, 5),
        PdfFetchState::Failed { .. }
    ));
    assert!(!html_path.exists());

    // 6. Oversized PDF returns TooLarge and leaves no file.
    let large_path = folder.path().join("large.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 6,
        url: format!("{base}/large.pdf"),
        user_agent: String::new(),
        path: large_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024),
    });
    assert_eq!(host.fetch_result(signed_in, 6), PdfFetchState::TooLarge);
    assert!(!large_path.exists());

    // 7. A person's pane cannot use FetchPdf.
    let person_path = folder.path().join("person.pdf");
    host.send(Request::FetchPdf {
        pane: person,
        job: 7,
        url: format!("{base}/public.pdf"),
        user_agent: String::new(),
        path: person_path.to_string_lossy().into_owned(),
        max_bytes: Some(1024 * 1024),
    });
    assert!(matches!(
        host.fetch_result(person, 7),
        PdfFetchState::Failed { .. }
    ));
    assert!(!person_path.exists());

    // 8. Cancelling a slow fetch removes its partial file.
    let slow_path = folder.path().join("slow.pdf");
    host.send(Request::FetchPdf {
        pane: signed_in,
        job: 8,
        url: format!("{base}/slow.pdf"),
        user_agent: String::new(),
        path: slow_path.to_string_lossy().into_owned(),
        max_bytes: None,
    });
    loop {
        if let Event::PdfFetch {
            pane: p,
            job: 8,
            state: PdfFetchState::Progress { received, .. },
        } = host.next(Duration::from_secs(30))
            && p == signed_in
            && received > 0
        {
            break;
        }
    }
    host.send(Request::CancelPdfFetch {
        pane: signed_in,
        job: 8,
    });
    host.send(Request::Ping { serial: 1 });
    while !matches!(
        host.next(Duration::from_secs(30)),
        Event::Pong { serial: 1 }
    ) {}
    assert!(!slow_path.exists(), "cancelled fetch left partial file");
}
