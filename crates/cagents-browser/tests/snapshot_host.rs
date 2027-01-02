//! The snapshot host, run for real: it draws pages at their content's
//! height, in the color scheme asked for, inside Chromium's sandbox, and a
//! page that tries every way out it has reaches nothing. And the pane host's
//! pages run in the same sandbox wherever it can run, as its greeting says.
//!
//! It needs the CEF runtime the build linked. The snapshot host is
//! headless; the pane host needs the Wayland display it is given.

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
    protocol::{self as wire, Event, PaneId, Request, Sandbox, SnapshotOutcome, SnapshotView},
    snapshot::png_size,
    transport::{self, Channel},
};

struct Host {
    channel: Channel,
    child: Child,
    profile: PathBuf,
    /// Whether dropping it removes the profile.
    owns_profile: bool,
    sandbox: Sandbox,
}

impl Host {
    fn start(name: &str) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-snapshot-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        Self::start_with(&profile, true, |command| {
            command.env(wire::ROLE_ENV, wire::SNAPSHOT_ROLE);
        })
    }

    /// A pane host on `profile`, which the caller removes.
    fn panes(profile: &std::path::Path, display: &Compositor, sandbox_off: bool) -> Self {
        Self::start_with(profile, false, |command| {
            command
                .env_remove(wire::ROLE_ENV)
                .env("WAYLAND_DISPLAY", &display.socket)
                .env(wire::FRAMES_ENV, wire::SOFTWARE_FRAMES);
            if sandbox_off {
                command.env(wire::SANDBOX_ENV, wire::SANDBOX_OFF);
            } else {
                command.env_remove(wire::SANDBOX_ENV);
            }
        })
    }

    fn start_with(
        profile: &std::path::Path,
        owns_profile: bool,
        role: impl FnOnce(&mut Command),
    ) -> Self {
        let profile = profile.to_path_buf();
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs = transport::above_stdio(theirs.into()).unwrap();
        let number = theirs.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env_remove(wire::DEVTOOLS_ENV)
            .stdin(Stdio::null())
            .process_group(0);
        role(&mut command);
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
        let mut host = Self {
            channel: ours,
            child,
            profile,
            owns_profile,
            sandbox: Sandbox::On,
        };
        host.channel
            .send(
                &Request::Hello {
                    protocol: wire::PROTOCOL_VERSION,
                    display: None,
                    relays: false,
                },
                &[],
            )
            .unwrap();
        match host.next(Duration::from_secs(30)).0 {
            Event::Ready {
                protocol, sandbox, ..
            } => {
                assert_eq!(protocol, wire::PROTOCOL_VERSION);
                host.sandbox = sandbox;
            }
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

    /// Opens a pane on a page and waits for its first frame, by which time
    /// its renderer runs.
    fn open_pane(&self) {
        self.channel
            .send(
                &Request::Open {
                    pane: PaneId(1),
                    url: "data:text/html,<p>sandboxed?</p>".into(),
                    size: wire::Size::new(320, 240),
                    scale: 1.0,
                    hidden: false,
                    covered: false,
                    focused: true,
                    profile: None,
                    browser: None,
                    driven: false,
                    software: true,
                    scroll: None,
                },
                &[],
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.next(remaining).0 {
                Event::Frame { .. } => return,
                Event::Failed { message, .. } => panic!("the pane failed: {message}"),
                _ => {}
            }
        }
    }

    /// How many processes run in Chromium's sandbox, the sandboxed zygote
    /// and the renderers forked from it, which keep its command line, if
    /// all of them are in a user namespace of their own and no process was
    /// told to run without it; `None` otherwise.
    fn sandboxed(&self) -> Option<usize> {
        let ours = std::fs::read_link("/proc/self/ns/user").unwrap();
        let apart = |pid: &u32| {
            std::fs::read_link(format!("/proc/{pid}/ns/user")).is_ok_and(|theirs| theirs != ours)
        };
        let unsandboxed = |pid: &u32| {
            let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            String::from_utf8_lossy(&line).contains("--no-zygote-sandbox")
        };
        let zygotes: Vec<u32> = self
            .processes("--type=zygote")
            .into_iter()
            .filter(|pid| !unsandboxed(pid))
            .chain(self.processes("--type=renderer"))
            .collect();
        (self.processes("--no-sandbox").is_empty()
            && !zygotes.is_empty()
            && zygotes.iter().all(apart))
        .then_some(zygotes.len())
    }

    /// Each process of the host, with its user namespace and command line,
    /// for a failure to show.
    fn describe(&self) -> String {
        self.processes("")
            .into_iter()
            .map(|pid| {
                let ns = std::fs::read_link(format!("/proc/{pid}/ns/user")).unwrap_or_default();
                let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let line = String::from_utf8_lossy(&line).replace('\0', " ");
                format!(
                    "\n{pid} {} {}",
                    ns.display(),
                    line.chars().take(300).collect::<String>()
                )
            })
            .collect()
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
        if self.owns_profile {
            let _ = std::fs::remove_dir_all(&self.profile);
        }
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

    assert_eq!(host.sandbox, Sandbox::On);
    // Its renderers have gone with their pages.
    assert!(
        host.sandboxed().is_some(),
        "the host's processes run sandboxed: {}",
        host.describe()
    );
}

#[test]
fn the_self_test_draws_a_page_and_cleans_up() {
    let temporary = tempfile::tempdir().unwrap();
    let run = |runtime: Option<&std::path::Path>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command.arg("--self-test").env("TMPDIR", temporary.path());
        if let Some(runtime) = runtime {
            command.env("CAGENTS_CEF_RUNTIME", runtime);
        }
        let output = command.output().unwrap();
        let left: Vec<_> = std::fs::read_dir(temporary.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "it left {left:?} behind: {output:?}");
        output
    };
    let output = run(None);
    assert!(output.status.success(), "{output:?}");
    // libcef still loads, but Chromium's data files aren't where the host
    // looks, as in a package that left them out.
    let empty = tempfile::tempdir().unwrap();
    assert!(!run(Some(empty.path())).status.success());
}

/// A Wayland compositor for the pane host, which needs one even for panes
/// it draws offscreen: the session's, or else a headless KWin of the
/// test's own.
struct Compositor {
    socket: std::ffi::OsString,
    child: Option<Child>,
}

impl Compositor {
    fn start() -> Option<Self> {
        if let Some(socket) = std::env::var_os("WAYLAND_DISPLAY") {
            return Some(Self {
                socket,
                child: None,
            });
        }
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
        let socket = format!("cagents-cef-sandbox-test-{}", std::process::id());
        let child = Command::new("kwin_wayland")
            .args([
                "--virtual",
                "--no-lockscreen",
                "--width",
                "640",
                "--height",
                "480",
            ])
            .arg("--socket")
            .arg(&socket)
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .ok()?;
        let compositor = Self {
            socket: socket.clone().into(),
            child: Some(child),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !runtime.join(&socket).exists() {
            assert!(
                Instant::now() < deadline,
                "the headless compositor didn't start"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Some(compositor)
    }
}

impl Drop for Compositor {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn panes_run_sandboxed_where_they_can_and_say_once_when_they_dont() {
    let Some(display) = Compositor::start() else {
        eprintln!("skipped: no Wayland display, and no kwin_wayland to start one");
        return;
    };
    let profile = tempfile::tempdir().unwrap();
    let host = Host::panes(profile.path(), &display, false);
    let before = host.sandboxed();
    host.open_pane();
    // The host's word holds: Chromium's sandbox is on where it said so,
    // as it is on every machine these tests run on that allows it, and the
    // pane's renderer joins it.
    match cagents_browser::sandbox::unavailable() {
        None => {
            assert_eq!(host.sandbox, Sandbox::On);
            let (Some(before), Some(after)) = (before, host.sandboxed()) else {
                panic!("the pane's pages run sandboxed: {}", host.describe());
            };
            assert!(after > before, "a sandboxed renderer: {}", host.describe());
        }
        Some(why) => {
            assert_eq!(host.sandbox, Sandbox::Off { why, notify: true });
            assert!(!host.processes("--no-sandbox").is_empty());
        }
    }
    drop(host);

    // Turned off, the pages run outside it, and the person is told once.
    let host = Host::panes(profile.path(), &display, true);
    let why = wire::Unsandboxed::TurnedOff;
    assert_eq!(host.sandbox, Sandbox::Off { why, notify: true });
    host.open_pane();
    assert!(!host.processes("--no-sandbox").is_empty());
    assert_eq!(host.sandboxed(), None, "{}", host.describe());
    drop(host);
    let host = Host::panes(profile.path(), &display, true);
    assert_eq!(host.sandbox, Sandbox::Off { why, notify: false });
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
