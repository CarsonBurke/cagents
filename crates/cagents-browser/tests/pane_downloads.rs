//! Downloads in the person's pane, run for real against a local server: a
//! file goes where the UI says, after redirects, form posts and sign-ins as
//! the page's own requests would make them; a page's downloads after its
//! first, without the person asking, are marked to be asked about; one
//! interrupted stays until resumed or cancelled; and one the UI cancels, or a
//! closing pane leaves, leaves nothing behind.
//!
//! It needs the CEF runtime the build linked. Without a compositor the host
//! draws offscreen, as `HEADLESS_ENV` asks, so it needs no display.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cagents_browser::{
    protocol::{self as wire, DownloadDecision, DownloadState, Event, PaneId, Request, Size},
    transport::{self, Channel},
};

const ZIP: &[u8] = b"PK\x03\x04 a zip archive, or its start";
const CSV: &str = "name,count\nalpha,1\nbeta,2\n";

/// Answers one request on `stream`, as the routes below say.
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
    let (mut cookie, mut length) = (String::new(), 0usize);
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
            break;
        }
        let (name, value) = header.split_once(':').unwrap_or_default();
        match name.to_ascii_lowercase().as_str() {
            "cookie" => cookie = value.trim().to_owned(),
            "content-length" => length = value.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let body = String::from_utf8_lossy(&body);
    let attachment = |name: &str, kind: &str, bytes: &[u8]| {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Disposition: attachment; filename=\"{name}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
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
    let refused =
        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
    let response = match (method.as_str(), path.as_str()) {
        ("GET", "/report.zip") => attachment("report.zip", "application/zip", ZIP),
        ("GET", "/export") => {
            b"HTTP/1.1 302 Found\r\nLocation: /data.csv\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec()
        }
        ("GET", "/data.csv") => attachment("data.csv", "text/csv", CSV.as_bytes()),
        ("GET", "/form") => page(
            "<form method=post action=/posted><input name=rows value=all></form>\
             <script>document.forms[0].submit()</script>",
            "",
        ),
        ("POST", "/posted") if body.contains("rows=all") => {
            attachment("posted.csv", "text/csv", CSV.as_bytes())
        }
        ("GET", "/login") => page("signed in", "Set-Cookie: session=secret; Path=/\r\n"),
        ("GET", "/private.zip") if cookie.contains("session=secret") => {
            attachment("private.zip", "application/zip", ZIP)
        }
        ("GET", "/broken.bin") => {
            // Half a file, then the server hangs up, every time.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"broken.bin\"\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&[3u8; 512 * 1024]);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return;
        }
        ("GET", "/slow-finish.bin") => {
            // Streams 12 chunks of 32 KiB with short pauses so a test can
            // retire the pane mid-transfer and verify it still finishes.
            let chunks = 12usize;
            let chunk = [9u8; 32 * 1024];
            let total = chunks * chunk.len();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"slow-finish.bin\"\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            for _ in 0..chunks {
                if stream.write_all(&chunk).is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            return;
        }
        ("GET", "/slow.bin") => {
            // A file that never finishes: a chunk at a time until the
            // browser hangs up.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"slow.bin\"\r\nContent-Length: 1073741824\r\nConnection: close\r\n\r\n";
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            let chunk = [7u8; 64 * 1024];
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline && stream.write_all(&chunk).is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
            return;
        }
        _ => refused,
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

const PANE: PaneId = PaneId(1);

impl Host {
    fn start(name: &str) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-downloads-test-{name}-{}",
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
            // Offscreen, and with no keyring to ask.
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
        });
        match host.next(Duration::from_secs(30)) {
            Event::Ready { protocol, .. } => assert_eq!(protocol, wire::PROTOCOL_VERSION),
            other => panic!("expected Ready, got {other:?}"),
        }
        host.send(Request::Open {
            pane: PANE,
            url: "about:blank".into(),
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: true,
            focused: false,
            profile: None,
            driven: false,
            software: true,
            scroll: None,
        });
        host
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

    /// The next download event, skipping everything else.
    fn download(&self) -> (u32, DownloadState) {
        loop {
            if let Event::Download { pane, id, state } = self.next(Duration::from_secs(30)) {
                assert_eq!(pane, PANE);
                return (id, state);
            }
        }
    }

    fn decide(&self, id: u32, decision: DownloadDecision) {
        self.send(Request::DownloadDecision {
            pane: PANE,
            id,
            decision,
        });
    }

    fn navigate(&self, url: String) {
        self.send(Request::Navigate {
            pane: PANE,
            url,
            fresh: false,
        });
    }

    /// Loads `url` and saves the download it starts into `folder`, under
    /// the name the host suggests, which must be `name`, and whether the
    /// person is to be asked about it, which must be `unasked`.
    fn save(&self, url: String, name: &str, folder: &Path, unasked: bool) -> Vec<u8> {
        self.navigate(url);
        self.accept(name, folder, unasked)
    }

    /// Saves the download that starts next, as [`Host::save`] does.
    fn accept(&self, name: &str, folder: &Path, unasked: bool) -> Vec<u8> {
        let (id, started) = self.download();
        let DownloadState::Started {
            name: suggested,
            unasked: asks,
            ..
        } = started
        else {
            panic!("expected the download to start, got {started:?}");
        };
        assert_eq!(suggested, name);
        assert_eq!(asks, unasked, "{name}");
        let path = folder.join(name);
        self.decide(
            id,
            DownloadDecision::Accept {
                path: path.to_string_lossy().into_owned(),
            },
        );
        loop {
            match self.download() {
                (
                    done,
                    DownloadState::Done {
                        path: written,
                        bytes,
                    },
                ) if done == id => {
                    assert_eq!(Path::new(&written), path);
                    let contents = std::fs::read(&path).unwrap();
                    assert_eq!(contents.len() as u64, bytes);
                    return contents;
                }
                (failed, DownloadState::Failed { reason }) if failed == id => {
                    panic!("{name} failed: {reason}")
                }
                (interrupted, DownloadState::Interrupted { reason }) if interrupted == id => {
                    panic!("{name} interrupted: {reason}")
                }
                _ => {}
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

/// Waits for `folder` to hold nothing, as it does once Chromium has
/// removed a cancelled download's partial file.
fn emptied(folder: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::fs::read_dir(folder).unwrap().next().is_none() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn downloads_follow_the_page_s_requests_into_the_folder_given() {
    let base = serve();
    let host = Host::start("save");
    let folder = tempfile::tempdir().unwrap();

    // The pane's first download goes ahead; the rest, which nobody pressed
    // anything for, are to be asked about.
    let zip = host.save(
        format!("{base}/report.zip"),
        "report.zip",
        folder.path(),
        false,
    );
    assert_eq!(zip, ZIP);
    // A redirect is followed to the file.
    let csv = host.save(format!("{base}/export"), "data.csv", folder.path(), true);
    assert_eq!(csv, CSV.as_bytes());
    // A form's post is the request that downloads.
    let posted = host.save(format!("{base}/form"), "posted.csv", folder.path(), true);
    assert_eq!(posted, CSV.as_bytes());
    // The page's sign-in carries over to the download, and one the person
    // asked for again goes ahead.
    let login = format!("{base}/login");
    host.navigate(login.clone());
    let mut on_login = false;
    loop {
        match host.next(Duration::from_secs(30)) {
            Event::Address { url, .. } if url == login => on_login = true,
            Event::Loading { loading: false, .. } if on_login => break,
            _ => {}
        }
    }
    host.send(Request::StartDownload {
        pane: PANE,
        url: format!("{base}/private.zip"),
    });
    let private = host.accept("private.zip", folder.path(), false);
    assert_eq!(private, ZIP);
}

#[test]
fn a_cancelled_or_abandoned_download_leaves_nothing() {
    let base = serve();
    let host = Host::start("cancel");
    let folder = tempfile::tempdir().unwrap();

    // Cancelled while it is written.
    host.navigate(format!("{base}/slow.bin"));
    let (id, started) = host.download();
    assert!(
        matches!(
            started,
            DownloadState::Started {
                total: Some(1_073_741_824),
                ..
            }
        ),
        "{started:?}"
    );
    host.decide(
        id,
        DownloadDecision::Accept {
            path: folder
                .path()
                .join("slow.bin")
                .to_string_lossy()
                .into_owned(),
        },
    );
    loop {
        match host.download() {
            (progress, DownloadState::Progress { received, .. })
                if progress == id && received > 0 =>
            {
                break;
            }
            (
                other,
                DownloadState::Done { .. }
                | DownloadState::Failed { .. }
                | DownloadState::Interrupted { .. },
            ) if other == id => {
                panic!("the slow download ended by itself")
            }
            _ => {}
        }
    }
    host.decide(id, DownloadDecision::Cancel);
    loop {
        match host.download() {
            (ended, DownloadState::Failed { .. }) if ended == id => break,
            (ended, DownloadState::Done { .. }) if ended == id => panic!("cancelled, yet done"),
            _ => {}
        }
    }
    assert!(emptied(folder.path()), "the partial file stays");

    // Cancelled before it was given a place: nothing is written.
    host.navigate(format!("{base}/report.zip"));
    let (id, _) = host.download();
    host.decide(id, DownloadDecision::Cancel);
    // Abandoned with its pane, while written.
    host.navigate(format!("{base}/slow.bin"));
    let (id, _) = host.download();
    host.decide(
        id,
        DownloadDecision::Accept {
            path: folder
                .path()
                .join("slow.bin")
                .to_string_lossy()
                .into_owned(),
        },
    );
    loop {
        if let (progress, DownloadState::Progress { .. }) = host.download()
            && progress == id
        {
            break;
        }
    }
    host.send(Request::Close { pane: PANE });
    while !matches!(host.next(Duration::from_secs(30)), Event::Closed { .. }) {}
    assert!(emptied(folder.path()), "a closed pane's download stays");
}

#[test]
fn an_interrupted_download_waits_to_be_resumed_or_cancelled() {
    let base = serve();
    let host = Host::start("interrupted");
    let folder = tempfile::tempdir().unwrap();

    host.navigate(format!("{base}/broken.bin"));
    let (id, _) = host.download();
    host.decide(
        id,
        DownloadDecision::Accept {
            path: folder
                .path()
                .join("broken.bin")
                .to_string_lossy()
                .into_owned(),
        },
    );
    // Chromium may try again by itself first; whatever it does, the
    // download is interrupted, not over.
    loop {
        match host.download() {
            (interrupted, DownloadState::Interrupted { .. }) if interrupted == id => break,
            (ended, state @ (DownloadState::Done { .. } | DownloadState::Failed { .. }))
                if ended == id =>
            {
                panic!("the broken download ended: {state:?}")
            }
            _ => {}
        }
    }
    // Resumed, it is interrupted again, as the server breaks it again.
    host.decide(id, DownloadDecision::Resume);
    loop {
        match host.download() {
            (interrupted, DownloadState::Interrupted { .. }) if interrupted == id => break,
            (ended, state @ (DownloadState::Done { .. } | DownloadState::Failed { .. }))
                if ended == id =>
            {
                panic!("the resumed download ended: {state:?}")
            }
            _ => {}
        }
    }
    host.decide(id, DownloadDecision::Cancel);
    loop {
        match host.download() {
            (ended, DownloadState::Failed { .. }) if ended == id => break,
            (ended, DownloadState::Done { .. }) if ended == id => panic!("cancelled, yet done"),
            _ => {}
        }
    }
    assert!(emptied(folder.path()), "the partial file stays");
}

#[test]
fn a_retired_pane_keeps_its_download_until_it_finishes_then_closes() {
    let base = serve();
    let host = Host::start("retire-finish");
    let folder = tempfile::tempdir().unwrap();

    host.navigate(format!("{base}/slow-finish.bin"));
    let (id, started) = host.download();
    assert!(
        matches!(
            started,
            DownloadState::Started {
                name,
                total: Some(393_216),
                ..
            } if name == "slow-finish.bin"
        ),
        "expected slow-finish.bin to start"
    );
    let path = folder.path().join("slow-finish.bin");
    host.decide(
        id,
        DownloadDecision::Accept {
            path: path.to_string_lossy().into_owned(),
        },
    );
    // Wait until bytes are flowing, then retire the pane.
    loop {
        match host.download() {
            (progress, DownloadState::Progress { received, .. })
                if progress == id && received > 0 =>
            {
                break;
            }
            (other, DownloadState::Done { .. }) if other == id => {
                panic!("finished before pane could be retired")
            }
            (other, state @ (DownloadState::Failed { .. } | DownloadState::Interrupted { .. }))
                if other == id =>
            {
                panic!("unexpected state before retire: {state:?}")
            }
            _ => {}
        }
    }

    host.send(Request::Retire { pane: PANE });

    // The download must finish and report Done BEFORE the host closes the pane.
    let mut done_bytes = None;
    let mut closed = false;
    while !closed {
        match host.next(Duration::from_secs(30)) {
            Event::Download {
                pane,
                id: event_id,
                state:
                    DownloadState::Done {
                        path: written,
                        bytes,
                    },
            } if pane == PANE && event_id == id => {
                assert_eq!(Path::new(&written), path);
                done_bytes = Some(bytes);
            }
            Event::Download {
                pane,
                id: event_id,
                state: DownloadState::Failed { reason },
            } if pane == PANE && event_id == id => {
                panic!("retired pane download failed: {reason}");
            }
            Event::Closed { pane } if pane == PANE => {
                assert!(
                    done_bytes.is_some(),
                    "retired pane must not close before reporting DownloadState::Done"
                );
                closed = true;
            }
            _ => {}
        }
    }
    let contents = std::fs::read(&path).unwrap();
    assert_eq!(done_bytes, Some(393_216));
    assert_eq!(contents.len(), 393_216);
    assert!(contents.iter().all(|&byte| byte == 9));

    // Retiring a pane while a download is waiting in `Stage::Asked` keeps it
    // alive until the UI cancels it, then closes it immediately.
    let asked = PaneId(3);
    host.send(Request::Open {
        pane: asked,
        url: format!("{base}/report.zip"),
        size: Size::new(400, 300),
        scale: 1.0,
        hidden: true,
        focused: false,
        profile: None,
        driven: false,
        software: true,
        scroll: None,
    });
    let asked_id = loop {
        if let Event::Download {
            pane,
            id,
            state: DownloadState::Started { .. },
        } = host.next(Duration::from_secs(30))
            && pane == asked
        {
            break id;
        }
    };
    host.send(Request::Retire { pane: asked });
    host.send(Request::DownloadDecision {
        pane: asked,
        id: asked_id,
        decision: DownloadDecision::Cancel,
    });
    while !matches!(host.next(Duration::from_secs(30)), Event::Closed { pane } if pane == asked) {}

    // Retiring a pane with no active downloads closes it immediately.
    let idle = PaneId(2);
    host.send(Request::Open {
        pane: idle,
        url: "about:blank".into(),
        size: Size::new(400, 300),
        scale: 1.0,
        hidden: true,
        focused: false,
        profile: None,
        driven: false,
        software: true,
        scroll: None,
    });
    host.send(Request::Retire { pane: idle });
    while !matches!(host.next(Duration::from_secs(30)), Event::Closed { pane } if pane == idle) {}
}

#[test]
fn a_retired_pane_allows_resume_and_cancel_and_closes_on_cancel() {
    let base = serve();
    let host = Host::start("retire-resume-cancel");
    let folder = tempfile::tempdir().unwrap();

    host.navigate(format!("{base}/broken.bin"));
    let (id, _) = host.download();
    host.decide(
        id,
        DownloadDecision::Accept {
            path: folder
                .path()
                .join("broken.bin")
                .to_string_lossy()
                .into_owned(),
        },
    );
    loop {
        match host.download() {
            (interrupted, DownloadState::Interrupted { .. }) if interrupted == id => break,
            (ended, state @ (DownloadState::Done { .. } | DownloadState::Failed { .. }))
                if ended == id =>
            {
                panic!("the broken download ended: {state:?}")
            }
            _ => {}
        }
    }

    // Retire the pane while the download is interrupted; it stays alive.
    host.send(Request::Retire { pane: PANE });

    // Resuming on a retired pane still works (and interrupts again here).
    host.decide(id, DownloadDecision::Resume);
    loop {
        match host.next(Duration::from_secs(30)) {
            Event::Download {
                pane,
                id: interrupted,
                state: DownloadState::Interrupted { .. },
            } if pane == PANE && interrupted == id => break,
            Event::Closed { pane } if pane == PANE => {
                panic!("retired pane closed while interrupted download was still active")
            }
            Event::Download {
                pane,
                id: ended,
                state: state @ (DownloadState::Done { .. } | DownloadState::Failed { .. }),
            } if pane == PANE && ended == id => {
                panic!("the resumed download ended: {state:?}")
            }
            _ => {}
        }
    }

    // Cancelling the interrupted download reports Failed and then closes the
    // retired pane, leaving no partial file behind.
    host.decide(id, DownloadDecision::Cancel);
    let mut failed = false;
    let mut closed = false;
    while !closed {
        match host.next(Duration::from_secs(30)) {
            Event::Download {
                pane,
                id: ended,
                state: DownloadState::Failed { .. },
            } if pane == PANE && ended == id => {
                failed = true;
            }
            Event::Closed { pane } if pane == PANE => {
                assert!(
                    failed,
                    "retired pane must report Failed before closing on cancel"
                );
                closed = true;
            }
            _ => {}
        }
    }
    assert!(emptied(folder.path()), "the partial file stays");
}
