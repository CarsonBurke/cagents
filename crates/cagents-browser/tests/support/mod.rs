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
    child: Child,
    profile: PathBuf,
    /// Whether the profile goes with this host rather than with another.
    owns_profile: bool,
}

/// The pane [`Host::open`] opens.
pub const PANE: PaneId = PaneId(1);

impl Host {
    pub fn start(name: &str) -> Self {
        Self::start_window(name, false)
    }

    /// Starts a host with a DevTools pipe, for a window that can hand it a
    /// socket to the daemon.
    pub fn start_relaying(name: &str) -> Self {
        Self::start_window(name, true)
    }

    fn start_window(name: &str, relays: bool) -> Self {
        let profile = std::env::temp_dir().join(format!(
            "cagents-pane-host-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&profile);
        let host = Self::launch(profile, true, relays);
        host.until(|event| matches!(event, Event::Ready { .. }).then_some(()));
        host
    }

    /// Starts another host with this one's profile, as another window does.
    pub fn start_beside(&self) -> Self {
        Self::launch(self.profile.clone(), false, false)
    }

    /// Ends the host and starts it again on the same profile.
    pub fn restart(&mut self) {
        self.end();
        // The old one's profile is the new one's now.
        let owns_profile = std::mem::take(&mut self.owns_profile);
        *self = Self::launch(self.profile.clone(), owns_profile, false);
        self.until(|event| matches!(event, Event::Ready { .. }).then_some(()));
    }

    fn launch(profile: PathBuf, owns_profile: bool, relays: bool) -> Self {
        // What the browser reads, and the host writes to it; then what the
        // browser writes, and the host reads.
        let pipes = relays.then(|| {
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
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env_remove(wire::ROLE_ENV)
            .env_remove(wire::DEVTOOLS_ENV)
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
            child,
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
        self.send(Request::Open {
            pane: PANE,
            url,
            size: Size::new(400, 300),
            scale: 1.0,
            hidden: false,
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Ends the processes that show the host's pages, as a crash of one does.
    /// Chromium forks them from its sandboxed zygote, whose command line they
    /// keep: they are the ones that started nothing themselves.
    pub fn kill_pages(&self) {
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
                std::iter::successors(Some(pid), |&pid| parent(pid))
                    .any(|pid| pid == self.child.id())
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
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !matches!(self.child.try_wait(), Ok(Some(_))) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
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
