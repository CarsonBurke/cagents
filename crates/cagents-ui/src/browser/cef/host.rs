//! The CEF browser host, which every window of this cagents instance shares:
//! finding it or starting it beside this executable, talking to it without ever
//! waiting on it, and letting go of it.

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

use cagents::companion::Product;
use cagents_browser::{
    protocol::{self as wire, Event, Request},
    rendezvous,
    transport::{Channel, Received, above_stdio},
};

/// How often a window looks for the host again before it says that the browser
/// doesn't start. Each time another host was ending or starting just then.
const ATTEMPTS: u32 = 5;

/// How long a host another window started may take to answer this one. A hung
/// one never does, and keeps the profile until its windows are closed.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// How long after a request the host is asked whether it acts on them, so that a
/// person at work in a page has it answer once in a while, not each time.
const PING_AFTER: Duration = Duration::from_secs(2);

/// How long after an answer is overdue this window looks once more before it
/// gives up.
const GRACE: Duration = Duration::from_secs(2);

/// How long another version's window had the browser for it to have been a wait
/// rather than one more failed attempt: a host that can't tell who has the
/// profile gives up sooner.
const REAL_WAIT: Duration = Duration::from_secs(5);

// Why there is no browser, as said after "The browser couldn't start: ".
pub(super) const UNANSWERED: &str =
    "the one your other windows share isn't responding. Try again in a moment";
const HOSTED: &str =
    "a window opened from a cagents chat or terminal has it. Close that window, then retry";
const HELD: &str = "another copy of cagents has it. Close your other cagents windows, then retry";
const STOPPED: &str = "it stopped unexpectedly. Try again, or open the page in your system browser";
const KEPT_CLOSING: &str = "it kept closing before it answered. Try again in a moment";
const NOT_INSTALLED: &str = "it isn't installed with this copy of cagents. Reinstall cagents, or \
    open the page in your system browser";

/// What a pane says where the cause is for the log alone.
const NOT_STARTED: &str =
    "The browser couldn't start. Try again, or open the page in your system browser.";

/// Why no browser serves a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoBrowser {
    /// In words for the person, to say after "The browser couldn't start: ".
    Plain(String),
    /// An error's own text, for the log.
    Unexpected(String),
}

/// What an error says of itself isn't for the person.
impl From<String> for NoBrowser {
    fn from(error: String) -> Self {
        Self::Unexpected(error)
    }
}

impl From<&str> for NoBrowser {
    fn from(error: &str) -> Self {
        Self::Unexpected(error.to_owned())
    }
}

impl NoBrowser {
    fn plain(why: impl Into<String>) -> Self {
        Self::Plain(why.into())
    }

    /// Another browser has the profile, as [`HELD`] says, or one that Chromium's
    /// lock gives another computer's name: no window here can free that.
    fn held() -> Self {
        Self::other_name().unwrap_or_else(|| Self::plain(HELD))
    }

    fn other_name() -> Option<Self> {
        let name = rendezvous::held_under_other_name(&profile_directory()?)?;
        Some(Self::Plain(format!(
            "it is in use under another computer name, {name}. Close cagents there, then retry, \
             or open the page in your system browser"
        )))
    }

    /// What a host said as it gave up before it served this window. Chromium gives
    /// up on a profile with such a lock too, and doesn't say that it is why.
    pub(super) fn said_by_host(message: String) -> Self {
        if wire::REFUSALS.contains(&message.as_str()) {
            return Self::Plain(message);
        }
        match Self::other_name() {
            Some(why) => {
                tracing::error!(message, "the browser couldn't start");
                why
            }
            None => Self::Unexpected(message),
        }
    }

    /// What the pane says, the rest going to the log.
    pub(super) fn reason(self) -> String {
        match self {
            Self::Plain(why) => super::could_not_start(&why),
            Self::Unexpected(error) => {
                tracing::error!(error, "the browser couldn't start");
                NOT_STARTED.to_owned()
            }
        }
    }
}

type Outbox = VecDeque<(Request, Vec<OwnedFd>)>;

pub(super) struct Host {
    channel: Channel,
    /// How it exited, once it has, if this window started it.
    exit: Option<Receiver<ExitStatus>>,
    /// The first message, until the socket took it.
    greeting: Outbox,
    /// Requests that wait for the greeting's answer or for room in the socket,
    /// in order, with what they carry.
    outbox: Outbox,
    /// It answered the greeting. Before that, a host-wide failure is why it
    /// couldn't start.
    pub(super) ready: bool,
    /// Another version's window has the browser. The socket closes once it lets
    /// go, for this window to start over.
    waits: Option<Instant>,
    display: Option<wire::Display>,
    relays: bool,
    attempts: u32,
    greeted: Instant,
    answers: Answers,
    /// When its answer was first seen to be overdue.
    overdue: Option<Instant>,
}

/// Whether the host still acts on what it is asked. Most requests have no answer
/// of their own, so a ping goes after them, which a host that hangs never
/// answers.
#[derive(Debug, Default)]
struct Answers {
    /// When the first request went that no ping followed yet.
    asked: Option<Instant>,
    /// The ping that waits for its answer, and since when.
    pinged: Option<(u64, Instant)>,
    pings: u64,
}

impl Answers {
    fn asked(&mut self, now: Instant) {
        self.asked.get_or_insert(now);
    }

    /// The ping to send now, if one is due.
    fn due(&mut self, now: Instant) -> Option<u64> {
        if self.pinged.is_some() || now < self.asked? + PING_AFTER {
            return None;
        }
        self.asked = None;
        self.pings += 1;
        self.pinged = Some((self.pings, now));
        Some(self.pings)
    }

    fn answered(&mut self, serial: u64) {
        self.pinged.take_if(|(pinged, _)| *pinged == serial);
    }

    /// How long from `now` it still has to answer, while that is awaited.
    fn answers_within(&self, now: Instant) -> Option<Duration> {
        self.pinged
            .map(|(_, since)| (since + ANSWER_TIMEOUT).saturating_duration_since(now))
    }

    /// How long from `now` until there is something to do.
    fn wakes_within(&self, now: Instant) -> Option<Duration> {
        self.answers_within(now).or_else(|| {
            self.asked
                .map(|asked| (asked + PING_AFTER).saturating_duration_since(now))
        })
    }
}

/// Both sides of a pipe for the host's DevTools endpoint: Chromium's, which go
/// on descriptors 3 and 4, and the host's own, which it relays to the daemon.
/// All are numbered 10 or above, so that moving Chromium's clobbers none, and
/// close on exec.
struct DevtoolsPipe {
    browser_reads: OwnedFd,
    browser_writes: OwnedFd,
    from_browser: OwnedFd,
    to_browser: OwnedFd,
}

impl DevtoolsPipe {
    fn new() -> io::Result<Self> {
        let pipe = || -> io::Result<(OwnedFd, OwnedFd)> {
            let mut ends = [0; 2];
            // SAFETY: pipe2 writes two descriptors into the array or fails.
            if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both descriptors were just created and nothing else owns
            // them.
            let (reads, writes) =
                unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
            Ok((above_stdio(reads)?, above_stdio(writes)?))
        };
        let (browser_reads, to_browser) = pipe()?;
        let (from_browser, browser_writes) = pipe()?;
        Ok(Self {
            browser_reads,
            browser_writes,
            from_browser,
            to_browser,
        })
    }
}

impl Host {
    /// Connects to the host this instance's windows share, or starts it if none
    /// runs, and greets it. Its answer arrives as an event. This window can hand
    /// the host a socket to the daemon if it `relays`.
    pub(super) fn reach(display: Option<wire::Display>, relays: bool) -> Result<Self, NoBrowser> {
        if rendezvous::hosted().is_some() {
            return Self::attempt(display, relays, Outbox::new(), 1);
        }
        // One opened from the tray has to wait for its launcher to be gone, or
        // the host would refuse it. This socket closes once it is, for the
        // window to start over; nothing else waits meanwhile.
        let (channel, launching) = Channel::pair().map_err(|error| error.to_string())?;
        std::thread::Builder::new()
            .name("cagents-browser-launch".into())
            .spawn(move || {
                rendezvous::self_hosted();
                drop(launching);
            })
            .map_err(|error| format!("could not wait for the launcher: {error}"))?;
        Ok(Self::greeting(
            channel,
            None,
            display,
            relays,
            Outbox::new(),
            0,
        ))
    }

    /// Looks for the host again, one having ended or sent this window to
    /// another before it took anything, with what it was asked.
    pub(super) fn start_over(self) -> Result<Self, NoBrowser> {
        let attempts = next_attempt(self.attempts, self.waits.map(|since| since.elapsed()))?;
        Self::attempt(self.display, self.relays, self.outbox, attempts)
    }

    fn attempt(
        display: Option<wire::Display>,
        relays: bool,
        outbox: Outbox,
        attempts: u32,
    ) -> Result<Self, NoBrowser> {
        let profile = profile()?;
        let (channel, exit) = match connect(&profile)? {
            Some(channel) => (channel, None),
            None => {
                let (channel, exit) = spawn(&profile)?;
                (channel, Some(exit))
            }
        };
        Ok(Self::greeting(
            channel, exit, display, relays, outbox, attempts,
        ))
    }

    /// The host at the other end of `channel`, yet to be greeted.
    fn greeting(
        channel: Channel,
        exit: Option<Receiver<ExitStatus>>,
        display: Option<wire::Display>,
        relays: bool,
        outbox: Outbox,
        attempts: u32,
    ) -> Self {
        let greeting = Request::Hello {
            protocol: wire::PROTOCOL_VERSION,
            display: display.clone(),
            relays,
        };
        Self {
            channel,
            exit,
            greeting: Outbox::from([(greeting, Vec::new())]),
            outbox,
            ready: false,
            waits: None,
            display,
            relays,
            attempts,
            greeted: Instant::now(),
            answers: Answers::default(),
            overdue: None,
        }
    }

    /// Whether this window started it.
    pub(super) fn is_ours(&self) -> bool {
        self.exit.is_some()
    }

    /// Whether its socket closing means to start over, rather than that it
    /// failed: it never served this window, and isn't one this window started
    /// that couldn't.
    pub(super) fn starts_over(&self) -> bool {
        !self.ready && (self.waits() || !self.is_ours())
    }

    /// Another version's window has the browser. Nothing is imported once it lets
    /// go: the person is told so now.
    pub(super) fn wait_for_other(&mut self) {
        self.waits.get_or_insert_with(Instant::now);
        self.outbox.retain(|(request, _)| {
            !matches!(
                request,
                Request::ImportCookies { .. } | Request::CancelImport { .. }
            )
        });
    }

    pub(super) fn waits(&self) -> bool {
        self.waits.is_some()
    }

    /// It answered the greeting: what waited for that goes now.
    pub(super) fn serves(&mut self) {
        self.ready = true;
        if !self.outbox.is_empty() {
            self.answers.asked(Instant::now());
        }
    }

    /// It answered ping `serial`.
    pub(super) fn answered(&mut self, serial: u64) {
        self.answers.answered(serial);
    }

    /// Asks the host whether it still acts on requests, once some went that
    /// nothing says it did.
    pub(super) fn ping(&mut self, now: Instant) {
        if self.ready
            && let Some(serial) = self.answers.due(now)
        {
            self.outbox
                .push_back((Request::Ping { serial }, Vec::new()));
        }
    }

    /// How long from `now` the host still has to answer, while that is awaited:
    /// the greeting, if another window started it, or a ping.
    pub(super) fn answers_within(&self, now: Instant) -> Option<Duration> {
        if self.ready {
            return self.answers.answers_within(now);
        }
        (self.starts_over() && !self.waits())
            .then(|| (self.greeted + ANSWER_TIMEOUT).saturating_duration_since(now))
    }

    /// Whether the time it had to answer is over, and was already [`GRACE`] ago:
    /// if this window was held up instead, the answer is read meanwhile.
    pub(super) fn is_hung(&mut self, now: Instant) -> bool {
        if self.answers_within(now).is_none_or(|left| !left.is_zero()) {
            self.overdue = None;
            return false;
        }
        now.saturating_duration_since(*self.overdue.get_or_insert(now)) >= GRACE
    }

    /// How long from `now` until it is to be pinged or given up on.
    pub(super) fn wakes_within(&self, now: Instant) -> Option<Duration> {
        if let Some(overdue) = self.overdue {
            return Some((overdue + GRACE).saturating_duration_since(now));
        }
        if self.ready {
            self.answers.wakes_within(now)
        } else {
            self.answers_within(now)
        }
    }

    pub(super) fn socket(&self) -> BorrowedFd<'_> {
        self.channel.as_fd()
    }

    /// Queues a request; it goes as soon as the host has answered the greeting
    /// and the socket takes it.
    pub(super) fn send(&mut self, request: Request) {
        self.send_with(request, Vec::new());
    }

    /// Queues a request that carries descriptors.
    pub(super) fn send_with(&mut self, request: Request, fds: Vec<OwnedFd>) {
        if !self.ready && !still_matters(&mut self.outbox, &request) {
            return;
        }
        self.outbox.push_back((request.bounded(), fds));
        if self.ready {
            self.answers.asked(Instant::now());
        }
    }

    /// Whether requests wait for room in the socket.
    pub(super) fn backlogged(&self) -> bool {
        !self.greeting.is_empty() || self.ready && !self.outbox.is_empty()
    }

    /// Sends what the socket takes without waiting.
    pub(super) fn flush(&mut self) -> io::Result<()> {
        drain(&self.channel, &mut self.greeting)?;
        if self.ready {
            drain(&self.channel, &mut self.outbox)?;
        }
        Ok(())
    }

    /// The next event if one is queued. `Ok(None)` means none is; an
    /// `UnexpectedEof` error means the host is gone.
    pub(super) fn receive(&self) -> io::Result<Option<Received<Event>>> {
        match self.channel.try_recv() {
            Ok(Some(received)) => Ok(Some(received)),
            Ok(None) => Err(io::ErrorKind::UnexpectedEof.into()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Why the host, whose socket just closed, is gone, as the panes it
    /// served say it. The exit of one this window started follows the socket's
    /// closing at once.
    pub(super) fn ended(&self) -> String {
        describe_exit(
            self.exit
                .as_ref()
                .and_then(|exit| exit.recv_timeout(Duration::from_millis(250)).ok()),
            self.ready,
        )
    }

    /// Lets go of the host, which ends once no window has it.
    pub(super) fn leave(mut self) {
        let _ = self.flush();
        let _ = self.channel.shutdown();
    }

    /// As one another window started.
    #[cfg(test)]
    pub(super) fn connected(&mut self) {
        self.exit = None;
    }

    #[cfg(test)]
    pub(super) fn fixture() -> (Self, Channel) {
        let (ui, peer) = Channel::pair().expect("socketpair for fixture host");
        // As one this window started, which gives no exit.
        let (_, exit) = mpsc::channel();
        (
            Self {
                channel: ui,
                exit: Some(exit),
                greeting: Outbox::new(),
                outbox: Outbox::new(),
                ready: true,
                waits: None,
                display: None,
                relays: false,
                attempts: 1,
                greeted: Instant::now(),
                answers: Answers::default(),
                overdue: None,
            },
            peer,
        )
    }
}

/// Which attempt comes after number `attempt`, which ended after another
/// version's window had the browser for `waited`, if one did.
fn next_attempt(attempt: u32, waited: Option<Duration>) -> Result<u32, NoBrowser> {
    match waited {
        Some(waited) if waited >= REAL_WAIT => Ok(1),
        _ if attempt < ATTEMPTS => Ok(attempt + 1),
        Some(_) => Err(NoBrowser::held()),
        None => Err(NoBrowser::plain(KEPT_CLOSING)),
    }
}

/// The host that serves this instance's windows, if one does. One that agents'
/// processes answer for is none.
fn connect(profile: &Path) -> Result<Option<Channel>, NoBrowser> {
    let channel = rendezvous::connect(profile).map_err(|error| match error.kind() {
        io::ErrorKind::WouldBlock => NoBrowser::plain(UNANSWERED),
        _ => NoBrowser::Unexpected(format!("could not look for the browser host: {error}")),
    })?;
    let Some(channel) = channel else {
        return Ok(None);
    };
    match rendezvous::admits(&channel) {
        Ok(true) => Ok(Some(channel)),
        Ok(false) => Err(NoBrowser::plain(HOSTED)),
        // Such as one that just ended.
        Err(error) => {
            tracing::warn!(%error, "could not tell what answers as the browser host");
            Ok(None)
        }
    }
}

/// Starts a host for `profile`, returning this window's connection to it and
/// how it exits.
fn spawn(profile: &Path) -> Result<(Channel, Receiver<ExitStatus>), NoBrowser> {
    let program = Product::Browser
        .beside_current()
        .map_err(|error| format!("could not find the browser host: {error}"))?;
    if !program.exists() {
        return Err(NoBrowser::plain(NOT_INSTALLED));
    }
    let (ours, theirs) = Channel::pair().map_err(|error| error.to_string())?;
    // Above 3 and 4, where the DevTools pipe goes.
    let theirs = above_stdio(theirs.into()).map_err(|error| error.to_string())?;
    let inherited = theirs.as_raw_fd();
    // Whether or not this window reaches the daemon: one that joins may.
    let pipe = DevtoolsPipe::new()
            .inspect_err(|error| {
                tracing::warn!(%error, "could not make the browser's DevTools pipe; agents can't drive its panes");
            })
            .ok();
    let numbers: Option<[RawFd; 4]> = pipe.as_ref().map(|pipe| {
        [
            pipe.browser_reads.as_raw_fd(),
            pipe.browser_writes.as_raw_fd(),
            pipe.from_browser.as_raw_fd(),
            pipe.to_browser.as_raw_fd(),
        ]
    });
    let mut command = Command::new(&program);
    command
        .env(wire::SOCKET_ENV, inherited.to_string())
        .env("CAGENTS_BROWSER_PROFILE", profile)
        .env(wire::SHARES_ENV, "1")
        .stdin(Stdio::null())
        // Chromium's processes are one group, so ending it can reach all,
        // and none is in this window's, which it outlives.
        .process_group(0);
    match numbers {
        Some([.., from, to]) => command.env(wire::DEVTOOLS_ENV, format!("{from},{to}")),
        None => command.env_remove(wire::DEVTOOLS_ENV),
    };
    // SAFETY: between fork and exec this only makes async-signal-safe
    // calls on descriptors the child inherited.
    unsafe {
        command.pre_exec(move || {
            // The pair is close-on-exec, so no other child inherits the
            // host's end; this one must.
            if libc::fcntl(inherited, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            // Chromium's pipe is the browser reading 3 and writing 4;
            // dup2 leaves them open across exec, and the originals
            // close.
            if let Some([reads, writes, from, to]) = numbers
                && (libc::dup2(reads, 3) != 3
                    || libc::dup2(writes, 4) != 4
                    || libc::fcntl(from, libc::F_SETFD, 0) == -1
                    || libc::fcntl(to, libc::F_SETFD, 0) == -1)
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|error| format!("could not start {}: {error}", program.display()))?;
    drop(theirs);
    drop(pipe);
    Ok((ours, watch(child)?))
}

/// Waits for `child` on a thread of its own, as it may outlive this window's
/// need of it, and then ends what is left of its processes: those of a host that
/// crashed.
fn watch(mut child: Child) -> Result<Receiver<ExitStatus>, String> {
    let (exited, exit) = mpsc::channel();
    std::thread::Builder::new()
        .name("cagents-browser-exit".into())
        .spawn(move || {
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::uninit();
            // SAFETY: waits for a child nothing else reaps, writing only to
            // `info`.
            let exited_unreaped = loop {
                let waited = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        child.id(),
                        info.as_mut_ptr(),
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if waited == 0 {
                    break true;
                }
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break false;
                }
            };
            if let (true, Ok(group)) = (exited_unreaped, i32::try_from(child.id())) {
                // SAFETY: signalling the group the child led. It isn't reaped
                // yet, so its number names no other.
                unsafe { libc::killpg(group, libc::SIGKILL) };
            }
            if let Ok(status) = child.wait() {
                let _ = exited.send(status);
            }
        })
        .map_err(|error| format!("could not watch the browser host: {error}"))?;
    Ok(exit)
}

/// Where the host keeps its profile: cookies, storage and caches, one per
/// cagents instance.
fn profile_directory() -> Option<PathBuf> {
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join("browser-cef"),
    )
}

/// [`profile_directory`], which is there and only the person's once this answers.
fn profile() -> Result<PathBuf, String> {
    let directory = profile_directory().ok_or("no data directory for the browser profile")?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not protect {}: {error}", directory.display()))?;
    }
    Ok(directory)
}

/// Whether a host yet to serve this window should hear `request` once it does,
/// after what waits in `outbox`, from which this takes what `request` replaces.
/// The wait can be long, where another version's window has the browser.
fn still_matters(outbox: &mut Outbox, request: &Request) -> bool {
    let Some(pane) = request.pane() else {
        return true;
    };
    match request {
        // It was never open.
        Request::Close { .. } => {
            outbox.retain(|(waiting, _)| waiting.pane() != Some(pane));
            false
        }
        // What was asked of a page that isn't there yet.
        Request::Back { .. }
        | Request::Forward { .. }
        | Request::Reload { .. }
        | Request::Stop { .. }
        | Request::Find { .. }
        | Request::StopFinding { .. } => false,
        Request::Navigate { .. }
        | Request::Zoom { .. }
        | Request::Resize { .. }
        | Request::SetHidden { .. }
        | Request::SetFocus { .. }
        | Request::SetDriven { .. } => {
            let kind = std::mem::discriminant(request);
            outbox.retain(|(waiting, _)| {
                waiting.pane() != Some(pane) || std::mem::discriminant(waiting) != kind
            });
            true
        }
        _ => !request.is_input(),
    }
}

/// Sends `outbox`'s requests in order until the socket is full.
fn drain(channel: &Channel, outbox: &mut Outbox) -> io::Result<()> {
    while let Some((request, fds)) = outbox.front() {
        let fds: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        match channel.try_send(request, &fds) {
            Ok(()) => {
                outbox.pop_front();
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            // One request that doesn't fit is lost, not the host.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                tracing::warn!(%error, "dropped a request to the browser host");
                outbox.pop_front();
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// What a pane says about a host that exited with `status`, having `served` this
/// window or not.
fn describe_exit(status: Option<std::process::ExitStatus>, served: bool) -> String {
    use std::os::unix::process::ExitStatusExt;
    let signal = status.and_then(|status| status.signal());
    match status {
        // The dynamic loader's status when a library is missing: the host
        // never ran.
        Some(status) if status.code() == Some(127) => {
            "The browser couldn't start: its CEF runtime \
            (libcef.so) is missing. Run scripts/cef-dist ensure, or reinstall cagents."
                .to_owned()
        }
        _ if !served => {
            if let Some(signal) = signal {
                tracing::warn!(signal, "the browser host crashed as it started");
            }
            super::could_not_start(STOPPED)
        }
        _ => match signal {
            Some(signal) => format!("{} (signal {signal})", super::HOST_GONE),
            None => super::HOST_GONE.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;

    #[test]
    fn an_exit_says_why_the_host_is_gone() {
        assert!(describe_exit(Some(ExitStatus::from_raw(127 << 8)), false).contains("libcef.so"));
        assert_eq!(
            describe_exit(Some(ExitStatus::from_raw(libc::SIGSEGV)), true),
            format!("{} (signal {})", super::super::HOST_GONE, libc::SIGSEGV)
        );
        assert_eq!(describe_exit(None, true), super::super::HOST_GONE);
        assert_eq!(
            describe_exit(Some(ExitStatus::from_raw(1 << 8)), true),
            super::super::HOST_GONE
        );
        assert_eq!(
            describe_exit(Some(ExitStatus::from_raw(libc::SIGSEGV)), false),
            super::super::could_not_start(STOPPED)
        );
    }

    /// However often other versions' windows have the browser first, a page that
    /// waited for them opens; a host that only fails isn't tried for good.
    #[test]
    fn only_attempts_that_waited_for_nobody_run_out() {
        assert_eq!(next_attempt(ATTEMPTS, Some(REAL_WAIT)), Ok(1));
        assert_eq!(next_attempt(1, None), Ok(2));
        assert_eq!(next_attempt(1, Some(Duration::ZERO)), Ok(2));
        assert_eq!(
            next_attempt(ATTEMPTS, None),
            Err(NoBrowser::plain(KEPT_CLOSING))
        );
        assert_eq!(
            next_attempt(ATTEMPTS, Some(Duration::from_secs(1))),
            Err(NoBrowser::plain(HELD))
        );
    }

    /// An error's own text means nothing to the person, who is told what to do.
    #[test]
    fn a_pane_says_why_there_is_no_browser_only_in_plain_words() {
        assert_eq!(
            NoBrowser::plain(HELD).reason(),
            format!("The browser couldn't start: {HELD}.")
        );
        for message in wire::REFUSALS {
            assert_eq!(
                NoBrowser::said_by_host(message.to_owned()).reason(),
                format!("The browser couldn't start: {message}.")
            );
        }
        for error in [
            NoBrowser::from("no presenter"),
            NoBrowser::said_by_host(
                "CEF failed to initialize (code 21); see cef.log in the profile".to_owned(),
            ),
        ] {
            assert_eq!(error.reason(), NOT_STARTED);
        }
    }

    #[test]
    fn a_request_too_large_to_send_is_dropped_and_the_rest_go() {
        let (ours, theirs) = Channel::pair().unwrap();
        let mut outbox = VecDeque::from([
            (Request::Ping { serial: 1 }, Vec::new()),
            // Queued past `send`, which would have clipped it.
            (
                Request::Navigate {
                    pane: wire::PaneId(1),
                    url: "a".repeat(wire::MAX_MESSAGE),
                    fresh: false,
                },
                Vec::new(),
            ),
            (Request::Ping { serial: 2 }, Vec::new()),
        ]);
        drain(&ours, &mut outbox).unwrap();
        assert!(outbox.is_empty());
        let serials: Vec<_> = std::iter::from_fn(|| theirs.try_recv::<Request>().ok().flatten())
            .map(|received| received.message)
            .collect();
        assert_eq!(
            serials,
            [Request::Ping { serial: 1 }, Request::Ping { serial: 2 }]
        );
    }

    /// A host that ends before it serves the window is asked again for what it
    /// was asked, and for no more than a page that opens now needs.
    #[test]
    fn what_waits_for_a_host_is_what_the_page_needs_once_it_opens() {
        let (mut host, _peer) = Host::fixture();
        host.ready = false;
        let (kept, closed) = (wire::PaneId(1), wire::PaneId(2));
        for pane in [kept, closed] {
            host.send(Request::Navigate {
                pane,
                url: "about:blank".into(),
                fresh: false,
            });
        }
        for hidden in [true, false, true] {
            host.send(Request::SetHidden {
                pane: kept,
                hidden,
                covered: false,
            });
        }
        host.send(Request::Wheel {
            pane: kept,
            x: 0.0,
            y: 0.0,
            dx: 0.0,
            dy: 1.0,
        });
        host.send(Request::Close { pane: closed });
        host.flush().unwrap();
        assert!(!host.backlogged(), "nothing is to go yet");
        let waiting: Vec<_> = host.outbox.iter().map(|(request, _)| request).collect();
        assert!(
            matches!(
                waiting[..],
                [
                    Request::Navigate { pane, .. },
                    Request::SetHidden { hidden: true, .. }
                ] if *pane == kept
            ),
            "{waiting:?}"
        );
    }

    #[test]
    fn a_window_starts_over_only_where_the_host_never_served_it() {
        let (mut host, _peer) = Host::fixture();
        assert!(!host.starts_over(), "it served, and crashed");
        host.ready = false;
        assert!(!host.starts_over(), "ours couldn't start");
        host.wait_for_other();
        assert!(host.starts_over());
        let (mut host, _peer) = Host::fixture();
        host.connected();
        assert!(!host.starts_over());
        assert_eq!(host.answers_within(Instant::now()), None, "it answered");
        host.ready = false;
        assert!(host.starts_over(), "it was ending as this window came");
        let greeted = host.greeted;
        assert_eq!(host.answers_within(greeted), Some(ANSWER_TIMEOUT));
        assert_eq!(
            host.answers_within(greeted + ANSWER_TIMEOUT * 2),
            Some(Duration::ZERO)
        );
        host.wait_for_other();
        assert_eq!(host.answers_within(greeted), None, "that can take long");
    }

    #[test]
    fn a_host_is_pinged_after_requests_and_hangs_once_it_answers_none() {
        let mut answers = Answers::default();
        let start = Instant::now();
        assert_eq!(answers.wakes_within(start), None, "it was asked nothing");
        answers.asked(start);
        answers.asked(start + PING_AFTER / 2);
        assert_eq!(answers.wakes_within(start), Some(PING_AFTER));
        assert_eq!(answers.due(start), None);
        let pinged = start + PING_AFTER;
        assert_eq!(answers.due(pinged), Some(1));
        assert_eq!(answers.answers_within(pinged), Some(ANSWER_TIMEOUT));

        // The answer says nothing of what was asked since.
        answers.asked(pinged);
        assert_eq!(answers.due(pinged + PING_AFTER), None, "one at a time");
        answers.answered(1);
        assert_eq!(answers.answers_within(pinged), None);
        assert_eq!(answers.wakes_within(pinged), Some(PING_AFTER));
        let again = pinged + PING_AFTER;
        assert_eq!(answers.due(again), Some(2));
        answers.answered(1);
        assert_eq!(
            answers.answers_within(again + ANSWER_TIMEOUT),
            Some(Duration::ZERO)
        );
        answers.answered(2);
        assert_eq!(answers.wakes_within(again), None, "it is asked no more");
    }
}
