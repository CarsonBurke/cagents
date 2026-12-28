//! The relay between this host's DevTools pipe and the daemon, through which
//! agents drive the panes they own (see [`cagents_os::browser_devtools`]).
//!
//! It runs on a thread of its own, so DevTools traffic, however heavy, never
//! waits on the message loop. The thread keeps the pipe for the host's
//! lifetime, since closing it would end DevTools here for good. Only a window
//! knows the daemon, so one is asked for a socket to it, and another the next
//! time; once there is one, the window that gave it may leave. Nothing here
//! decides what an agent may reach: the daemon does, and this side only says
//! which agent pane is which DevTools target.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cagents_ids::BrowserId;
use cagents_os::browser_devtools::{
    self as devtools, Kind, Notice, PipeMessage, PipeMessages, Report,
};

use crate::devtools::Pipe;

/// How much may wait to go either way before the relay stops reading the
/// side that sends it: two of the largest messages.
const BACKLOG: usize = 2 * devtools::MAX_FRAME;

/// How long the relay waits for a socket to the daemon before it asks again,
/// at first and at most.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(30);

/// The host's hold on the relay.
pub struct Relay {
    shared: Arc<Shared>,
}

/// What the relay asks of the host.
pub struct Host {
    /// Has a window hand the daemon a socket whose other end comes to
    /// [`Relay::link`], if any window can.
    pub ask: Box<dyn Fn() + Send>,
    /// Takes the panes an agent is connected to, each time the daemon says,
    /// and none once it is out of reach.
    pub connected: Box<dyn Fn(Vec<BrowserId>) + Send>,
}

struct Shared {
    /// What the message loop has to tell the daemon, in order.
    notices: Mutex<Vec<Notice>>,
    /// A socket to the daemon that a window gave.
    socket: Mutex<Option<UnixStream>>,
    /// A window that can reach the daemon joined.
    asks: AtomicBool,
    stopped: AtomicBool,
    wake: OwnedFd,
}

impl Shared {
    fn new() -> io::Result<Self> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            notices: Mutex::default(),
            socket: Mutex::default(),
            asks: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            // SAFETY: just created, owned by nothing else.
            wake: unsafe { OwnedFd::from_raw_fd(wake) },
        })
    }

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
    /// Starts relaying `pipe`. If it can't, the pipe closes, and agents can't
    /// drive this host's panes.
    pub fn start(pipe: Pipe, host: Host) -> io::Result<Self> {
        for fd in [&pipe.from_browser, &pipe.to_browser] {
            nonblocking(fd)?;
        }
        let shared = Arc::new(Shared::new()?);
        let thread = shared.clone();
        std::thread::Builder::new()
            .name("cagents-browser-devtools".into())
            .spawn(move || Thread::new(pipe, thread, host).run())?;
        Ok(Self { shared })
    }

    /// Takes a socket whose other end a window handed the daemon, unless the
    /// relay has one.
    pub fn link(&self, socket: UnixStream) {
        *lock(&self.shared.socket) = Some(socket);
        self.shared.wake();
    }

    /// A window that can reach the daemon joined: it is asked at once if the
    /// relay has no socket.
    pub fn joined(&self) {
        self.shared.asks.store(true, Ordering::Release);
        self.shared.wake();
    }

    /// Tells the daemon, now or once it is reachable, what became of an
    /// agent's pane.
    pub fn notice(&self, notice: Notice) {
        lock(&self.shared.notices).push(notice);
        self.shared.wake();
    }

    /// Closes the daemon's socket and the pipe, soon.
    pub fn stop(&self) {
        self.shared.stopped.store(true, Ordering::Release);
        self.shared.wake();
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: reading and setting the status flags of a descriptor this
    // owns. Each end of a pipe is its own open file, so the browser's end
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
            Err(error) => eprintln!("cagents-browser: dropped a DevTools message: {error}"),
        }
    }

    fn queue_notice(&mut self, notice: &Notice) {
        match serde_json::to_vec(notice) {
            Ok(body) => self.queue(Kind::Notice, &body),
            Err(error) => eprintln!("cagents-browser: could not encode a DevTools notice: {error}"),
        }
    }

    fn backlog(&self) -> usize {
        self.outbound.len() - self.sent
    }
}

struct Thread {
    pipe: Pipe,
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
    /// When to ask for a socket, while there is none.
    retry_at: Instant,
    retry: Duration,
    host: Host,
    /// The daemon said an agent is connected to some pane.
    any_connected: bool,
}

impl Thread {
    fn new(pipe: Pipe, shared: Arc<Shared>, host: Host) -> Self {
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
            host,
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
            self.connect();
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
        let notices = std::mem::take(&mut *lock(&self.shared.notices));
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

    /// Takes the socket a window gave, and tells the daemon the panes it
    /// should know; with none, asks a window for one when it is time.
    fn connect(&mut self) {
        let socket = lock(&self.shared.socket).take();
        let joined = self.shared.asks.swap(false, Ordering::AcqRel);
        if self.link.is_some() {
            return;
        }
        if let Some(socket) = socket {
            if let Err(error) = socket.set_nonblocking(true) {
                eprintln!("cagents-browser: could not use a socket to the daemon: {error}");
                return;
            }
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
        } else if joined || Instant::now() >= self.retry_at {
            (self.host.ask)();
            if joined {
                // What it waited so far was for want of a window.
                self.retry = RETRY_FIRST;
            }
            self.retry_at = Instant::now() + self.retry;
            self.retry = (self.retry * 2).min(RETRY_LAST);
        }
    }

    /// Drops the daemon's connection. Sessions it had stay open in the
    /// browser until the daemon that connects next detaches them.
    fn disconnect(&mut self, error: Option<io::Error>) {
        if self.link.take().is_some() {
            // No agent reaches a pane through a daemon out of reach.
            if std::mem::take(&mut self.any_connected) {
                (self.host.connected)(Vec::new());
            }
            if let Some(error) = error {
                eprintln!("cagents-browser: the daemon's DevTools relay ended: {error}");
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
                eprintln!("cagents-browser: the DevTools pipe failed: {error}");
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
                        eprintln!("cagents-browser: dropped a DevTools message larger than 64 MiB");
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
                    eprintln!("cagents-browser: the DevTools pipe closed: {error}");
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
                        "the daemon sent a notice",
                    )));
                }
                Ok(Some((Kind::Report, body, length))) => {
                    match serde_json::from_slice::<Report>(body) {
                        Ok(Report::Connected { browsers }) => {
                            self.any_connected = !browsers.is_empty();
                            (self.host.connected)(browsers);
                        }
                        Err(error) => {
                            eprintln!(
                                "cagents-browser: ignored a malformed DevTools report: {error}"
                            );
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
    use std::sync::atomic::AtomicUsize;

    use super::*;

    type Said = Arc<Mutex<Vec<Vec<BrowserId>>>>;

    /// A relay thread with a pipe for a browser and a socket for a daemon,
    /// what it said of the panes agents are connected to, and how often it
    /// asked for a socket.
    fn connected_relay() -> (Thread, UnixStream, Said, Arc<AtomicUsize>) {
        let pipe = || {
            let mut fds = [0; 2];
            // SAFETY: pipe2 fills both descriptors or fails.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            // SAFETY: just created, owned by nothing else.
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        };
        let ((from_browser, _), (_, to_browser)) = (pipe(), pipe());
        let shared = Arc::new(Shared::new().unwrap());
        let said = Arc::<Mutex<Vec<Vec<BrowserId>>>>::default();
        let heard = said.clone();
        let asked = Arc::<AtomicUsize>::default();
        let asks = asked.clone();
        let mut thread = Thread::new(
            Pipe {
                from_browser,
                to_browser,
            },
            shared,
            Host {
                ask: Box::new(move || {
                    asks.fetch_add(1, Ordering::Relaxed);
                }),
                connected: Box::new(move |browsers| heard.lock().unwrap().push(browsers)),
            },
        );
        let (ours, daemon) = UnixStream::pair().unwrap();
        *lock(&thread.shared.socket) = Some(ours);
        thread.connect();
        assert!(thread.link.is_some());
        assert_eq!(asked.load(Ordering::Relaxed), 0, "it had a socket");
        (thread, daemon, said, asked)
    }

    #[test]
    fn panes_an_agent_is_connected_to_clear_when_the_daemon_goes() {
        let (mut thread, mut daemon, said, _) = connected_relay();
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
    fn a_relay_without_a_socket_asks_a_window_and_a_new_one_at_once() {
        let (mut thread, daemon, _, asked) = connected_relay();
        thread.shared.asks.store(true, Ordering::Release);
        thread.connect();
        assert_eq!(asked.load(Ordering::Relaxed), 0, "it has a socket");

        daemon.shutdown(std::net::Shutdown::Both).unwrap();
        thread.read_daemon(&mut [0; 64]);
        thread.connect();
        assert_eq!(asked.load(Ordering::Relaxed), 0, "it waits first");
        thread.retry_at = Instant::now();
        thread.connect();
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        thread.connect();
        assert_eq!(asked.load(Ordering::Relaxed), 1, "it waits for the answer");
        thread.retry = RETRY_LAST;
        thread.shared.asks.store(true, Ordering::Release);
        thread.connect();
        assert_eq!(asked.load(Ordering::Relaxed), 2, "a window joined");
        assert!(thread.retry_at <= Instant::now() + RETRY_FIRST);
        let (ours, _daemon) = UnixStream::pair().unwrap();
        *lock(&thread.shared.socket) = Some(ours);
        thread.connect();
        assert!(thread.link.is_some());
        assert_eq!(thread.retry, RETRY_FIRST);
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
