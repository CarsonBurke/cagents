//! A pane host run for real, with no display, for tests to speak to as the UI
//! does.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    os::{
        fd::{AsFd, AsRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use cagents_browser::{
    agent,
    protocol::{self as wire, Event, PaneId, Request, Size},
    rendezvous,
    transport::{self, Channel},
};

use cagents_ids::BrowserId;

/// Serves the page `page` gives for each path, at the address returned, which
/// ends in a slash.
pub fn serve(page: impl Fn(&str) -> String + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let page = Arc::new(page);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let page = page.clone();
            std::thread::spawn(move || answer(stream, &*page));
        }
    });
    base
}

/// Reads one request from `stream` and answers it with its page.
pub fn answer(stream: impl Read + Write, page: &dyn Fn(&str) -> String) {
    respond(&mut BufReader::new(stream), page, None);
}

/// Answers each request that comes over `stream`, until one comes once it is
/// no longer to `stay` open.
pub fn answer_each(
    stream: impl Read + Write,
    page: &dyn Fn(&str) -> String,
    stay: &dyn Fn() -> bool,
) {
    let mut reader = BufReader::new(stream);
    while respond(&mut reader, page, Some(stay)) {}
}

fn respond(
    reader: &mut BufReader<impl Read + Write>,
    page: &dyn Fn(&str) -> String,
    stay: Option<&dyn Fn() -> bool>,
) -> bool {
    let mut asked = String::new();
    let read = reader.read_line(&mut asked).unwrap_or(0);
    // Whoever asks on a connection that ends unanswered asks again on a new one.
    if stay.is_some_and(|stay| read == 0 || !stay()) {
        return false;
    }
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 0 && !line.trim().is_empty() {
        line.clear();
    }
    let page = page(asked.split_whitespace().nth(1).unwrap_or("/"));
    let stream = reader.get_mut();
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{page}",
        page.len(),
        if stay.is_some() {
            "keep-alive"
        } else {
            "close"
        }
    );
    stream.flush().is_ok() && stay.is_some()
}

pub struct Host {
    channel: Channel,
    /// The host's process, for the window that started it.
    child: Option<Child>,
    profile: PathBuf,
    /// Whether the profile goes with this host rather than with another.
    owns_profile: bool,
}

/// No session bus, so that a test never reaches the person's keyring.
const NO_BUS: (&str, &str) = ("unix:path=/nonexistent", "");

/// The pane [`Host::open`] opens.
pub const PANE: PaneId = PaneId(1);

impl Host {
    pub fn start(name: &str) -> Self {
        Self::start_window(name, false, false, NO_BUS)
    }

    /// Starts a host on the session bus at `bus`, whose keyring it may use as it
    /// does on `desktop`.
    pub fn start_on_desktop(name: &str, bus: &str, desktop: &str) -> Self {
        Self::start_window(name, false, false, (bus, desktop))
    }

    /// Starts a host with a DevTools pipe, for a window that can hand it a
    /// socket to the daemon.
    pub fn start_relaying(name: &str) -> Self {
        Self::start_window(name, true, true, NO_BUS)
    }

    /// As [`Host::start_relaying`], for a window that shows another device's
    /// daemon, which it can't hand the host a socket to.
    pub fn start_unrelaying(name: &str) -> Self {
        Self::start_window(name, true, false, NO_BUS)
    }

    fn start_window(name: &str, pipe: bool, relays: bool, desktop: (&str, &str)) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-pane-host-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        let host = Self::launch(profile, true, pipe, relays, desktop);
        host.until(|event| matches!(event, Event::Ready { .. }).then_some(()));
        host
    }

    /// Starts another host with this one's profile, as another window does that
    /// found none listening.
    pub fn start_beside(&self) -> Self {
        Self::launch(self.profile.clone(), false, false, false, NO_BUS)
    }

    /// Connects to the running host as another window does, one that speaks
    /// `protocol`. None if no host listens.
    pub fn connect_as(&self, protocol: u32) -> Option<Self> {
        let channel = rendezvous::connect(&self.profile).unwrap()?;
        // One that just ended can't be looked at.
        assert!(rendezvous::admits(&channel).ok()?);
        let window = Self {
            channel,
            child: None,
            profile: self.profile.clone(),
            owns_profile: false,
        };
        // It may be ending, and have closed the socket already.
        let _ = window.channel.send(
            &Request::Hello {
                protocol,
                display: None,
                // Only a host started with a DevTools pipe asks.
                relays: true,
            },
            &[],
        );
        Some(window)
    }

    /// Another window with this one's profile, once it is served: it connects,
    /// or starts a host if none listens, and starts over as cagents does.
    pub fn beside(&self) -> Self {
        for _ in 0..5 {
            let window = self
                .connect_as(wire::PROTOCOL_VERSION)
                .unwrap_or_else(|| self.start_beside());
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                match window.channel.try_recv::<Event>() {
                    Ok(Some(received)) => match received.message {
                        Event::Ready { protocol, .. } => {
                            assert_eq!(protocol, wire::PROTOCOL_VERSION);
                            return window;
                        }
                        Event::Shared => break,
                        other => panic!("the pane host said {other:?} before it was ready"),
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
        panic!("no pane host served the window");
    }

    /// Closes the window's end, as one that closes or crashes does, leaving the
    /// host be.
    pub fn leave(&self) {
        let _ = self.channel.shutdown();
    }

    /// Whether the host closes its end within `time`, whatever it says before.
    pub fn is_let_go(&self, time: Duration) -> bool {
        let deadline = Instant::now() + time;
        while Instant::now() < deadline {
            match self.channel.try_recv::<Event>() {
                Ok(Some(_)) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) | Err(_) => return true,
            }
        }
        false
    }

    /// Whether the host this window started exits within `time`.
    pub fn exits(&mut self, time: Duration) -> bool {
        let child = self.child.as_mut().expect("the window started no host");
        let deadline = Instant::now() + time;
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Ends the host and starts it again on the same profile.
    pub fn restart(&mut self) {
        self.end();
        // The old one's profile is the new one's now.
        let owns_profile = std::mem::take(&mut self.owns_profile);
        *self = Self::launch(self.profile.clone(), owns_profile, false, false, NO_BUS);
        self.until(|event| matches!(event, Event::Ready { .. }).then_some(()));
    }

    fn launch(
        profile: PathBuf,
        owns_profile: bool,
        pipe: bool,
        relays: bool,
        (bus, desktop): (&str, &str),
    ) -> Self {
        // What the browser reads, and the host writes to it; then what the
        // browser writes, and the host reads.
        let pipes = pipe.then(|| {
            let end = |fd| transport::above_stdio(fd).unwrap();
            [(); 2].map(|()| {
                let (reads, writes) =
                    rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
                (end(reads), end(writes))
            })
        });
        let numbers = pipes.as_ref().map(|[to, from]| {
            [&to.0, &from.1, &from.0, &to.1].map(std::os::fd::AsRawFd::as_raw_fd)
        });
        let (ours, theirs) = Channel::pair().unwrap();
        let theirs = transport::above_stdio(theirs.into()).unwrap();
        let number = theirs.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cagents-browser"));
        command
            .env(wire::SOCKET_ENV, number.to_string())
            .env("CAGENTS_BROWSER_PROFILE", &profile)
            .env(wire::FRAMES_ENV, wire::SOFTWARE_FRAMES)
            .env(wire::HEADLESS_ENV, "1")
            .env("HOME", profile.join("home"))
            .env_remove("WAYLAND_DISPLAY")
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .env("XDG_CURRENT_DESKTOP", desktop)
            .env_remove(wire::ROLE_ENV)
            .env_remove(wire::DEVTOOLS_ENV)
            .env(wire::SHARES_ENV, "1")
            .stdin(Stdio::null())
            .process_group(0);
        if let Some([.., from, to]) = numbers {
            command.env(wire::DEVTOOLS_ENV, format!("{from},{to}"));
        }
        // SAFETY: only async-signal-safe calls on descriptors the child
        // inherited.
        unsafe {
            command.pre_exec(move || {
                let fd = std::os::fd::BorrowedFd::borrow_raw(number);
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
                if let Some([reads, writes, from, to]) = numbers
                    && (libc::dup2(reads, 3) != 3
                        || libc::dup2(writes, 4) != 4
                        || libc::fcntl(from, libc::F_SETFD, 0) == -1
                        || libc::fcntl(to, libc::F_SETFD, 0) == -1)
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().expect("start the pane host");
        drop(theirs);
        let host = Self {
            channel: ours,
            child: Some(child),
            profile,
            owns_profile,
        };
        host.send(Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display: None,
            relays,
        });
        host
    }

    pub fn open(&self, url: String, profile: Option<agent::Profile>) {
        self.open_as(PANE, url, profile, false);
    }

    pub fn open_in(&self, pane: PaneId, url: String, profile: Option<agent::Profile>) {
        self.open_as(pane, url, profile, false);
    }

    /// Opens a pane an agent drives.
    pub fn open_driven(&self, url: String, profile: agent::Profile) {
        self.open_as(PANE, url, Some(profile), true);
    }

    fn open_as(&self, pane: PaneId, url: String, profile: Option<agent::Profile>, driven: bool) {
        self.send(Request::Open {
            pane,
            url,
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: false,
            covered: false,
            focused: false,
            profile,
            browser: None,
            driven,
            software: true,
            scroll: None,
        });
    }

    /// Opens the page the daemon knows as `browser`, driven by its agent.
    pub fn open_known(&self, url: String, profile: agent::Profile, browser: BrowserId) {
        self.open_agents(url, profile, browser, true);
    }

    /// As [`Host::open_known`], in a window that shows the page or doesn't.
    pub fn open_agents(
        &self,
        url: String,
        profile: agent::Profile,
        browser: BrowserId,
        shown: bool,
    ) {
        self.open_agents_behind(url, profile, browser, shown, false);
    }

    /// As [`Host::open_agents`], where the window may have the page on screen
    /// behind something of its own.
    pub fn open_agents_behind(
        &self,
        url: String,
        profile: agent::Profile,
        browser: BrowserId,
        shown: bool,
        covered: bool,
    ) {
        self.send(Request::Open {
            pane: PANE,
            url,
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: !shown,
            covered,
            focused: false,
            profile: Some(profile),
            browser: Some(browser),
            driven: true,
            software: true,
            scroll: None,
        });
    }

    pub fn send(&self, request: Request) {
        self.channel.send(&request, &[]).unwrap();
    }

    /// Hands the host a socket to the daemon.
    pub fn send_relay(&self, socket: &UnixStream) {
        self.channel
            .send(&Request::Relay, &[socket.as_fd()])
            .unwrap();
    }

    /// The first event from now that `wanted` picks something from.
    pub fn until<T>(&self, mut wanted: impl FnMut(&Event) -> Option<T>) -> T {
        let mut others = Vec::new();
        self.within(Duration::from_secs(30), |event| {
            let found = wanted(event);
            if found.is_none() && !matches!(event, Event::Frame { .. }) {
                others.push(event.clone());
            }
            found
        })
        .unwrap_or_else(|| panic!("the pane host didn't say it, but {others:#?}"))
    }

    /// As [`Host::until`], or nothing once `time` has passed.
    pub fn within<T>(
        &self,
        time: Duration,
        mut wanted: impl FnMut(&Event) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + time;
        loop {
            match self.channel.try_recv::<Event>() {
                Ok(Some(received)) => {
                    if let Some(found) = wanted(&received.message) {
                        return Some(found);
                    }
                }
                Ok(None) => panic!("the pane host closed its socket"),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => panic!("reading the pane host: {error}"),
            }
        }
    }
}

impl Host {
    /// Ends the host with no warning, as a crash does.
    pub fn kill(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Ends the processes that show the host's pages, as a crash of one does.
    /// Chromium forks them from its sandboxed zygote, whose command line they
    /// keep: they are the ones that started nothing themselves.
    pub fn kill_pages(&self) {
        let host = self
            .child
            .as_ref()
            .expect("the window started no host")
            .id();
        let parent = |pid: u32| -> Option<u32> {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            let line = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
            line.trim().parse().ok()
        };
        let forks: Vec<u32> = std::fs::read_dir("/proc")
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .filter(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
                    let line = String::from_utf8_lossy(&line);
                    line.contains("--type=renderer")
                        || line.contains("--type=zygote") && !line.contains("--no-zygote-sandbox")
                })
            })
            .filter(|&pid| {
                std::iter::successors(Some(pid), |&pid| parent(pid)).any(|pid| pid == host)
            })
            .collect();
        let parents: Vec<u32> = forks.iter().filter_map(|&pid| parent(pid)).collect();
        let pages: Vec<u32> = forks
            .into_iter()
            .filter(|pid| !parents.contains(pid))
            .collect();
        assert!(!pages.is_empty(), "no process shows a page");
        for pid in pages {
            let pid = rustix::process::Pid::from_raw(pid.cast_signed()).unwrap();
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }

    fn end(&mut self) {
        let _ = self.channel.shutdown();
        if self.child.is_some() && !self.exits(Duration::from_secs(5)) {
            self.kill();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.end();
        if self.owns_profile {
            let _ = std::fs::remove_dir_all(&self.profile);
        }
    }
}
