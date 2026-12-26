//! The relay between the CEF host's DevTools pipe and the daemon, through
//! which agents drive the panes they own (see
//! [`crate::browser_agent::devtools`]).
//!
//! It runs on a thread of its own, so DevTools traffic, however heavy, never
//! waits on the client thread or the window. The thread keeps the pipe for
//! the host's lifetime, since closing it would end DevTools in that host for
//! good, and reconnects to a daemon that restarts. Nothing here decides what
//! an agent may reach: the daemon does, and this side only says which agent
//! pane is which DevTools target.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    browser_agent::devtools::{self, Kind, Notice, PipeMessage, PipeMessages, Report},
    model::BrowserId,
};

use super::host::DevtoolsPipe;

/// How much may wait to go either way before the relay stops reading the
/// side that sends it: two of the largest messages.
const BACKLOG: usize = 2 * devtools::MAX_FRAME;

/// How long the relay waits before trying an unreachable daemon again, at
/// first and at most.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(30);

/// The client thread's hold on the relay. Dropping it stops the relay.
pub(super) struct Relay {
    shared: Arc<Shared>,
}

/// Takes the panes an agent is connected to, each time the daemon says, and
/// none once it is out of reach.
pub(super) type OnConnected = Box<dyn Fn(Vec<BrowserId>) + Send>;

struct Shared {
    /// What the client thread has to tell the daemon, in order.
    notices: Mutex<Vec<Notice>>,
    stopped: AtomicBool,
    wake: OwnedFd,
}

impl Shared {
    fn wake(&self) {
        let one = 1u64;
        // SAFETY: an eight-byte write to an eventfd this owns.
        unsafe { libc::write(self.wake.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn clear(&self) {
        let mut count = 0u64;
        // SAFETY: an eight-byte read from a nonblocking eventfd this owns.
        unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
    }
}

impl Relay {
    /// Starts relaying `pipe`. `None`, and the pipe closed, if the thread
    /// can't start: agents then can't drive this host's panes.
    pub(super) fn start(pipe: DevtoolsPipe, connected: OnConnected) -> Option<Self> {
        let started = (|| -> io::Result<Self> {
            for fd in [&pipe.from_browser, &pipe.to_browser] {
                nonblocking(fd)?;
            }
            // SAFETY: eventfd returns a new descriptor or -1.
            let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
            if wake < 0 {
                return Err(io::Error::last_os_error());
            }
            let shared = Arc::new(Shared {
                notices: Mutex::new(Vec::new()),
                stopped: AtomicBool::new(false),
                // SAFETY: just created, owned by nothing else.
                wake: unsafe { OwnedFd::from_raw_fd(wake) },
            });
            let thread = shared.clone();
            std::thread::Builder::new()
                .name("cagents-cef-devtools".into())
                .spawn(move || Thread::new(pipe, thread, connected).run())?;
            Ok(Self { shared })
        })();
        started
            .inspect_err(|error| {
                tracing::warn!(%error, "could not start the DevTools relay; agents can't drive this browser's panes");
            })
            .ok()
    }

    /// Tells the daemon, now or once it is reachable, what became of an
    /// agent's pane.
    pub(super) fn notice(&self, notice: Notice) {
        self.shared
            .notices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(notice);
        self.shared.wake();
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.wake();
    }
}

fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: reading and setting the status flags of a descriptor this
    // owns. Each end of a pipe is its own open file, so the host's end
    // stays blocking.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags == -1 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The daemon's end of the relay while it is connected.
struct Link {
    socket: UnixStream,
    /// Bytes read that don't yet make a whole frame.
    inbound: Vec<u8>,
    /// Frames waiting for room in the socket, from `sent` on.
    outbound: Vec<u8>,
    sent: usize,
}

impl Link {
    fn queue(&mut self, kind: Kind, body: &[u8]) {
        match devtools::header(kind, body.len()) {
            Ok(header) => {
                self.outbound.extend_from_slice(&header);
                self.outbound.extend_from_slice(body);
            }
            Err(error) => tracing::debug!(%error, "dropped a DevTools message"),
        }
    }

    fn queue_notice(&mut self, notice: &Notice) {
        match serde_json::to_vec(notice) {
            Ok(body) => self.queue(Kind::Notice, &body),
            Err(error) => tracing::warn!(%error, "could not encode a DevTools notice"),
        }
    }

    fn backlog(&self) -> usize {
        self.outbound.len() - self.sent
    }
}

struct Thread {
    pipe: DevtoolsPipe,
    shared: Arc<Shared>,
    /// Which DevTools target each agent pane is, to tell each daemon that
    /// connects.
    targets: HashMap<BrowserId, String>,
    messages: PipeMessages,
    /// Whole messages, each NUL-terminated, waiting for room in the pipe,
    /// from `written` on. They outlive a daemon's connection, since a
    /// message cut off would garble the next.
    to_browser: Vec<u8>,
    written: usize,
    link: Option<Link>,
    retry_at: Instant,
    retry: Duration,
    /// Whether the last failure to reach the daemon was logged.
    quiet: bool,
    connected: OnConnected,
    /// The daemon said an agent is connected to some pane.
    any_connected: bool,
}

impl Thread {
    fn new(pipe: DevtoolsPipe, shared: Arc<Shared>, connected: OnConnected) -> Self {
        Self {
            pipe,
            shared,
            targets: HashMap::new(),
            messages: PipeMessages::default(),
            to_browser: Vec::new(),
            written: 0,
            link: None,
            retry_at: Instant::now(),
            retry: RETRY_FIRST,
            quiet: false,
            connected,
            any_connected: false,
        }
    }

    fn run(mut self) {
        let mut buffer = vec![0; 256 * 1024];
        loop {
            self.shared.clear();
            if self.shared.stopped.load(Ordering::Acquire) {
                return;
            }
            self.take_notices();
            if self.link.is_none() && Instant::now() >= self.retry_at {
                self.connect();
            }
            let ready = self.wait();
            if ready.from_browser && !self.read_browser(&mut buffer) {
                return;
            }
            if ready.to_browser && !self.write_browser() {
                return;
            }
            if ready.socket_in {
                self.read_daemon(&mut buffer);
            }
            if ready.socket_out {
                self.write_daemon();
            }
            if ready.socket_hangup {
                self.disconnect(None);
            }
        }
    }

    fn take_notices(&mut self) {
        let notices = std::mem::take(
            &mut *self
                .shared
                .notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for notice in notices {
            match &notice {
                Notice::Target { browser, target } => {
                    self.targets.insert(*browser, target.clone());
                }
                Notice::Gone { browser } => {
                    if self.targets.remove(browser).is_none() {
                        continue;
                    }
                }
                // Asked for once each daemon connects.
                Notice::Reports => continue,
            }
            if let Some(link) = &mut self.link {
                link.queue_notice(&notice);
            }
        }
    }

    /// Hands the daemon a new socket for the relay, and tells it the panes
    /// it should know.
    fn connect(&mut self) {
        match self.handoff() {
            Ok(socket) => {
                tracing::info!("relaying the browser's DevTools to the daemon");
                let mut link = Link {
                    socket,
                    inbound: Vec::new(),
                    outbound: Vec::new(),
                    sent: 0,
                };
                link.queue_notice(&Notice::Reports);
                for (browser, target) in &self.targets {
                    link.queue_notice(&Notice::Target {
                        browser: *browser,
                        target: target.clone(),
                    });
                }
                self.link = Some(link);
                self.retry = RETRY_FIRST;
                self.quiet = false;
            }
            Err(error) => {
                if !self.quiet {
                    tracing::info!(%error, "agents can't drive browser panes until the background service is reachable");
                    self.quiet = true;
                }
                self.retry_at = Instant::now() + self.retry;
                self.retry = (self.retry * 2).min(RETRY_LAST);
            }
        }
    }

    fn handoff(&self) -> Result<UnixStream, String> {
        let path = crate::terminal::existing_daemon_socket_path().map_err(|e| e.to_string())?;
        let mut client =
            crate::control::ControlClient::connect(&path).map_err(|error| error.to_string())?;
        let (ours, theirs) = UnixStream::pair().map_err(|error| error.to_string())?;
        client
            .browser_relay(theirs.into())
            .map_err(|error| error.to_string())?;
        ours.set_nonblocking(true)
            .map_err(|error| error.to_string())?;
        Ok(ours)
    }

    /// Drops the daemon's connection. Sessions it had stay open in the
    /// browser until the daemon that connects next detaches them.
    fn disconnect(&mut self, error: Option<io::Error>) {
        if self.link.take().is_some() {
            // No agent reaches a pane through a daemon out of reach.
            if std::mem::take(&mut self.any_connected) {
                (self.connected)(Vec::new());
            }
            match error {
                Some(error) => {
                    tracing::info!(%error, "the background service's DevTools relay ended")
                }
                None => tracing::info!("the daemon's DevTools relay ended"),
            }
            self.retry_at = Instant::now() + RETRY_FIRST;
        }
    }

    fn wait(&self) -> Ready {
        let backlog = self.link.as_ref().map_or(0, Link::backlog);
        let mut fds = vec![
            pollfd(self.shared.wake.as_raw_fd(), libc::POLLIN),
            pollfd(
                self.pipe.from_browser.as_raw_fd(),
                if backlog < BACKLOG { libc::POLLIN } else { 0 },
            ),
            pollfd(
                self.pipe.to_browser.as_raw_fd(),
                if self.written < self.to_browser.len() {
                    libc::POLLOUT
                } else {
                    0
                },
            ),
        ];
        if let Some(link) = &self.link {
            let mut events = 0;
            if self.to_browser.len() - self.written < BACKLOG {
                events |= libc::POLLIN;
            }
            if backlog > 0 {
                events |= libc::POLLOUT;
            }
            fds.push(pollfd(link.socket.as_raw_fd(), events));
        }
        let timeout = match self.link {
            Some(_) => -1,
            None => self
                .retry_at
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(i32::MAX as u128) as i32,
        };
        // SAFETY: polling descriptors this thread holds open throughout.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready <= 0 {
            return Ready::default();
        }
        let socket = fds.get(3).map_or(0, |fd| fd.revents);
        Ready {
            // A hang-up reads as the end of the stream.
            from_browser: fds[1].revents != 0,
            to_browser: fds[2].revents != 0,
            socket_in: socket & (libc::POLLIN | libc::POLLHUP) != 0,
            socket_out: socket & libc::POLLOUT != 0,
            socket_hangup: socket & (libc::POLLERR | libc::POLLNVAL) != 0,
        }
    }

    /// Relays what the browser wrote. `false` once the browser is gone.
    fn read_browser(&mut self, buffer: &mut [u8]) -> bool {
        let count = match read(&self.pipe.from_browser, buffer) {
            Ok(Some(0)) => return false,
            Ok(Some(count)) => count,
            Ok(None) => return true,
            Err(error) => {
                tracing::warn!(%error, "the browser's DevTools pipe failed");
                return false;
            }
        };
        let link = &mut self.link;
        // With no daemon there is no one to tell; a message still drains
        // whole, so the next one starts clean.
        self.messages.push(&buffer[..count], |message| {
            let error;
            let message = match message {
                PipeMessage::Whole(message) => message,
                PipeMessage::Oversized(head) => {
                    let Some(answer) = devtools::oversized_answer(head) else {
                        tracing::warn!("dropped a DevTools message larger than 64 MiB");
                        return;
                    };
                    error = answer;
                    error.as_bytes()
                }
            };
            if let Some(link) = link {
                link.queue(Kind::Cdp, message);
            }
        });
        if self.link.as_ref().is_some_and(|link| link.backlog() > 0) {
            self.write_daemon();
        }
        true
    }

    /// Writes what waits for the browser. `false` once it is gone.
    #[must_use = "the browser may be gone"]
    fn write_browser(&mut self) -> bool {
        while self.written < self.to_browser.len() {
            match write(&self.pipe.to_browser, &self.to_browser[self.written..]) {
                Ok(Some(count)) => self.written += count,
                Ok(None) => break,
                Err(error) => {
                    tracing::warn!(%error, "the browser's DevTools pipe closed");
                    return false;
                }
            }
        }
        compact(&mut self.to_browser, &mut self.written);
        true
    }

    fn read_daemon(&mut self, buffer: &mut [u8]) {
        let Some(link) = &mut self.link else { return };
        let count = match (&link.socket).read(buffer) {
            Ok(0) => return self.disconnect(None),
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return;
            }
            Err(error) => return self.disconnect(Some(error)),
        };
        link.inbound.extend_from_slice(&buffer[..count]);
        let mut used = 0;
        loop {
            match devtools::split_frame(&link.inbound[used..]) {
                Ok(Some((Kind::Cdp, message, length))) => {
                    self.to_browser.extend_from_slice(message);
                    self.to_browser.push(0);
                    used += length;
                }
                Ok(Some((Kind::Notice, _, _))) => {
                    return self.disconnect(Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the background service sent a notice",
                    )));
                }
                Ok(Some((Kind::Report, body, length))) => {
                    match serde_json::from_slice::<Report>(body) {
                        Ok(Report::Connected { browsers }) => {
                            self.any_connected = !browsers.is_empty();
                            (self.connected)(browsers);
                        }
                        Err(error) => {
                            tracing::debug!(%error, "ignored a malformed DevTools report")
                        }
                    }
                    used += length;
                }
                Ok(None) => break,
                Err(error) => return self.disconnect(Some(error)),
            }
        }
        link.inbound.drain(..used);
        // A browser that is gone is noticed by the read of its pipe.
        let _ = self.write_browser();
    }

    fn write_daemon(&mut self) {
        let Some(link) = &mut self.link else { return };
        while link.sent < link.outbound.len() {
            match (&link.socket).write(&link.outbound[link.sent..]) {
                Ok(count) => link.sent += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return self.disconnect(Some(error)),
            }
        }
        compact(&mut link.outbound, &mut link.sent);
    }
}

#[derive(Default)]
struct Ready {
    from_browser: bool,
    to_browser: bool,
    socket_in: bool,
    socket_out: bool,
    socket_hangup: bool,
}

fn pollfd(fd: i32, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// Drops the bytes of `buffer` before `start` once they are most of it, or
/// all of it once it is all sent.
fn compact(buffer: &mut Vec<u8>, start: &mut usize) {
    if *start == buffer.len() {
        buffer.clear();
        *start = 0;
    } else if *start > buffer.len() / 2 {
        buffer.drain(..*start);
        *start = 0;
    }
}

/// A nonblocking read: `Ok(None)` when nothing is ready.
fn read(fd: &OwnedFd, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        // SAFETY: reading into a buffer this borrows mutably.
        let count = unsafe { libc::read(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if count >= 0 {
            return Ok(Some(count as usize));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

/// A nonblocking write: `Ok(None)` when the pipe is full.
fn write(fd: &OwnedFd, bytes: &[u8]) -> io::Result<Option<usize>> {
    loop {
        // SAFETY: writing from a buffer this borrows.
        let count = unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len()) };
        if count >= 0 {
            return Ok(Some(count as usize));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A relay thread with a pipe for a browser and a socket for a daemon,
    /// and what it said of the panes agents are connected to.
    fn connected_relay() -> (Thread, UnixStream, Arc<Mutex<Vec<Vec<BrowserId>>>>) {
        let pipe = || {
            let mut fds = [0; 2];
            // SAFETY: pipe2 fills both descriptors or fails.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: just created, owned by nothing else.
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        };
        let ((from_browser, _), (_, to_browser)) = (pipe(), pipe());
        // SAFETY: eventfd returns a new descriptor or -1.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(wake >= 0);
        let shared = Arc::new(Shared {
            notices: Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            // SAFETY: just created, owned by nothing else.
            wake: unsafe { OwnedFd::from_raw_fd(wake) },
        });
        let said = Arc::<Mutex<Vec<Vec<BrowserId>>>>::default();
        let heard = said.clone();
        let mut thread = Thread::new(
            DevtoolsPipe {
                from_browser,
                to_browser,
            },
            shared,
            Box::new(move |browsers| heard.lock().unwrap().push(browsers)),
        );
        let (ours, daemon) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        thread.link = Some(Link {
            socket: ours,
            inbound: Vec::new(),
            outbound: Vec::new(),
            sent: 0,
        });
        (thread, daemon, said)
    }

    #[test]
    fn panes_an_agent_is_connected_to_clear_when_the_daemon_goes() {
        let (mut thread, mut daemon, said) = connected_relay();
        let browser = BrowserId::new();
        devtools::write_report(
            &mut daemon,
            &Report::Connected {
                browsers: vec![browser],
            },
        )
        .unwrap();
        let mut buffer = vec![0; 4096];
        thread.read_daemon(&mut buffer);
        assert_eq!(*said.lock().unwrap(), [vec![browser]]);
        // Shut the socket down rather than only closing this descriptor: a
        // child another test forks meanwhile holds a copy of it until exec,
        // and the relay would read nothing rather than its end.
        daemon.shutdown(std::net::Shutdown::Both).unwrap();
        drop(daemon);
        thread.read_daemon(&mut buffer);
        assert!(thread.link.is_none());
        assert_eq!(
            *said.lock().unwrap(),
            [vec![browser], vec![]],
            "no agent reaches a pane through a daemon that is gone"
        );
    }

    #[test]
    fn compacting_keeps_what_is_unsent() {
        let mut buffer = b"abcdef".to_vec();
        let mut start = 4;
        compact(&mut buffer, &mut start);
        assert_eq!((buffer.as_slice(), start), (&b"ef"[..], 0));
        let mut start = 2;
        compact(&mut buffer, &mut start);
        assert!(buffer.is_empty());
        let mut buffer = b"abcdef".to_vec();
        let mut start = 1;
        compact(&mut buffer, &mut start);
        assert_eq!((buffer.len(), start), (6, 1));
    }
}
