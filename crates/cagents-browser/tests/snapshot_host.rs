//! The snapshot host, run for real: it draws pages at their content's
//! height, in the color scheme asked for, inside Chromium's sandbox, and a
//! page that tries every way out it has reaches nothing.
//!
//! It needs the CEF runtime the build linked, and no display: the snapshot
//! host is headless.

use std::{
    io::Read,
    net::TcpListener,
    os::{
        fd::{AsFd, AsRawFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_browser::{
    protocol::{self as wire, Event, Request, SnapshotOutcome, SnapshotView},
    snapshot::png_size,
    transport::{self, Channel},
};

struct Host {
    channel: Channel,
    child: Child,
    profile: PathBuf,
}

impl Host {
    fn start(name: &str) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-snapshot-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs: std::os::fd::OwnedFd = theirs.into();
        let number = theirs.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env(wire::ROLE_ENV, wire::SNAPSHOT_ROLE)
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
        let child = command.spawn().expect("start the snapshot host");
        drop(theirs);
        let host = Self {
            channel: ours,
            child,
            profile,
        };
        host.channel
            .send(
                &Request::Hello {
                    protocol: wire::PROTOCOL_VERSION,
                    display: wire::Display {
                        main_device: 0,
                        formats: Vec::new(),
                    },
                },
                &[],
            )
            .unwrap();
        match host.next(Duration::from_secs(30)).0 {
            Event::Ready { protocol, .. } => assert_eq!(protocol, wire::PROTOCOL_VERSION),
            other => panic!("expected Ready, got {other:?}"),
        }
        host
    }

    fn next(&self, within: Duration) -> (Event, Vec<std::os::fd::OwnedFd>) {
        let deadline = Instant::now() + within;
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => return (received.message, received.fds),
                Ok(None) => panic!("the snapshot host closed its socket"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("reading the snapshot host: {error}"),
            }
            assert!(Instant::now() < deadline, "the snapshot host didn't answer");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Draws `page`, returning the PNG's size or why it failed.
    fn draw(&self, job: u64, page: &str, view: SnapshotView) -> Result<(u32, u32), String> {
        let fd = transport::sealed_bytes("page", page.as_bytes()).unwrap();
        self.channel
            .send(&Request::Snapshot { job, view }, &[fd.as_fd()])
            .unwrap();
        loop {
            match self.next(Duration::from_secs(20)) {
                (
                    Event::Snapshot {
                        job: answered,
                        outcome,
                    },
                    fds,
                ) if answered == job => {
                    return match outcome {
                        SnapshotOutcome::Drawn { size } => {
                            let image =
                                transport::attached_bytes(&fds[0], wire::MAX_SNAPSHOT_IMAGE)
                                    .unwrap();
                            let read = png_size(&image).expect("a PNG");
                            assert_eq!(read, (size.width, size.height));
                            Ok(read)
                        }
                        SnapshotOutcome::Failed { reason, .. } => Err(reason),
                    };
                }
                _ => {}
            }
        }
    }

    /// The Chromium processes of this host whose command line has `kind`.
    fn processes(&self, kind: &str) -> Vec<u32> {
        let group = self.child.id();
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .filter(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
                // The process group is the fifth field, after the command's
                // parenthesised name.
                let group_field = stat
                    .rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(2))
                    .and_then(|field| field.parse::<u32>().ok());
                let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                group_field == Some(group) && String::from_utf8_lossy(&line).contains(kind)
            })
            .collect()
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

const VIEW: SnapshotView = SnapshotView {
    width: 400,
    max_height: 600,
    scale: 2.0,
    dark: false,
};

#[test]
fn pages_are_drawn_at_their_height_in_the_scheme_asked_for_and_sandboxed() {
    let host = Host::start("draw");
    let short = "<!doctype html><style>html,body{margin:0;font:16px sans-serif}</style>\
        <div style='height:150px;background:#2a6'>Bundle size 1.2 MB → 640 KB ✓</div>";
    assert_eq!(host.draw(1, short, VIEW), Ok((800, 300)));

    let tall = "<!doctype html><style>body{margin:0}</style><div style='height:5000px'></div>";
    assert_eq!(host.draw(2, tall, VIEW), Ok((800, 1200)), "cut at the most");

    let schemed = "<!doctype html><style>html,body{margin:0} div{height:100px}\
        @media (prefers-color-scheme: dark){div{height:200px}}</style><div></div>";
    assert_eq!(host.draw(3, schemed, VIEW), Ok((800, 200)));
    let dark = SnapshotView { dark: true, ..VIEW };
    assert_eq!(host.draw(4, schemed, dark), Ok((800, 400)));

    // Chromium's sandbox is on: no process of the host runs without it,
    // and the zygote every renderer is forked from is in a user namespace
    // of its own.
    assert!(
        host.processes("--no-sandbox").is_empty(),
        "nothing runs unsandboxed"
    );
    let ours = std::fs::read_link("/proc/self/ns/user").unwrap();
    let sandboxed = host.processes("--type=zygote").into_iter().any(|zygote| {
        std::fs::read_link(format!("/proc/{zygote}/ns/user")).is_ok_and(|theirs| theirs != ours)
    });
    assert!(sandboxed, "a zygote runs in a namespace of its own");
}

#[test]
fn a_page_that_tries_every_way_out_reaches_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let reached = Arc::new(AtomicUsize::new(0));
    let counted = reached.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let watcher = std::thread::spawn(move || {
        while !stopping.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    let mut buffer = [0; 512];
                    let _ = stream.read(&mut buffer);
                }
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let origin = format!("http://127.0.0.1:{port}");
    let page = format!(
        r#"<!doctype html>
<link rel="dns-prefetch" href="{origin}/">
<link rel="preconnect" href="{origin}/">
<link rel="prefetch" href="{origin}/prefetch">
<link rel="stylesheet" href="{origin}/style.css">
<script type="speculationrules">{{"prefetch":[{{"source":"list","urls":["{origin}/rules"]}}]}}</script>
<img src="{origin}/image.png">
<iframe src="{origin}/frame"></iframe>
<form id="f" action="{origin}/form" method="post"><input name="a" value="b"></form>
<div style="height:120px">A page that tries to leave</div>
<script>
  fetch("{origin}/fetch").catch(() => {{}});
  try {{ navigator.sendBeacon("{origin}/beacon", "x"); }} catch (e) {{}}
  try {{ new WebSocket("ws://127.0.0.1:{port}/socket"); }} catch (e) {{}}
  try {{ new EventSource("{origin}/events"); }} catch (e) {{}}
  try {{
    const peer = new RTCPeerConnection({{iceServers: [{{urls: "turn:127.0.0.1:{port}?transport=tcp", username: "u", credential: "c"}}]}});
    peer.createDataChannel("x");
    peer.createOffer().then(offer => peer.setLocalDescription(offer));
  }} catch (e) {{}}
  try {{ window.open("{origin}/popup"); }} catch (e) {{}}
  try {{ document.getElementById("f").submit(); }} catch (e) {{}}
  setTimeout(() => {{ try {{ location.href = "{origin}/away"; }} catch (e) {{}} }}, 100);
</script>"#
    );
    let host = Host::start("escape");
    let drawn = host.draw(1, &page, VIEW);
    // Whatever the page started has had the settle time and more to land.
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, Ordering::Relaxed);
    watcher.join().unwrap();
    assert_eq!(
        reached.load(Ordering::Relaxed),
        0,
        "the page reached the listener"
    );
    let (width, height) = drawn.expect("the page is still drawn");
    assert_eq!(width, 800);
    assert!(height >= 240, "the page stayed where it was: {height}");
}
