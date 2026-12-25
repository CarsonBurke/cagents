//! One editor per settings directory.
//!
//! The first `ceditor` holds a lease on its settings directory's saved tabs
//! and listens on a socket beside it. A later launch hands its paths, with
//! any `FILE:LINE` place and the desktop's activation token, to that editor
//! and exits, so the two never restore and save the same session or keep
//! two buffers of one file. `--new-instance`, or `--wait`, opens an editor apart from it
//! that never takes the lease, so it neither restores nor saves the tabs,
//! and no later launch opens anything in it: a tool waiting on it, as
//! `EDITOR`, gets back only what it asked for.
//!
//! The lease and socket live in the user's runtime directory, named for the
//! settings directory, so editors with their own configuration, such as a
//! fixture's, stay independent even when they share a runtime directory.

use cagents::instance::OwnedLock;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

pub use cagents_ui_kit::line_target::{LineTarget, split_line};

/// A file or folder named on the command line, and where to put the caret.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    /// Absolute, so the editor that opens it needn't share the launch's
    /// working directory.
    #[serde(
        serialize_with = "crate::preferences::session_paths::serialize_one",
        deserialize_with = "crate::preferences::session_paths::deserialize_one"
    )]
    pub path: PathBuf,
    pub line: Option<LineTarget>,
}

impl Target {
    /// Reads `argument` against `cwd`. A path that exists is taken as named,
    /// even when it ends in `:digits`; otherwise a `:line[:column]` suffix
    /// whose remainder exists is a place in that file, as compilers print it.
    pub fn parse(argument: &Path, cwd: &Path) -> Self {
        let absolute = cwd.join(argument);
        if std::fs::symlink_metadata(&absolute).is_err()
            && let Some(text) = argument.to_str()
            && let (path, Some(line)) = split_line(text)
            && !path.is_empty()
            && cwd.join(path).exists()
        {
            return Self {
                path: cwd.join(path),
                line: Some(line),
            };
        }
        Self {
            path: absolute,
            line: None,
        }
    }
}

/// Reads each of `arguments` against `cwd`: the targets to open, and what to
/// say in the terminal about each one that isn't there or can't be looked at.
/// Asked before a launch hands anything over, so a mistyped name is told
/// where it was typed, whether or not a window is already open. Without a
/// `terminal`, as from a file manager, nobody would read that: every target
/// opens, and the window's notice names the ones that couldn't.
pub fn find_targets(
    arguments: &[PathBuf],
    cwd: &Path,
    terminal: bool,
) -> (Vec<Target>, Vec<String>) {
    let mut targets = Vec::new();
    let mut refused = Vec::new();
    for argument in arguments {
        let target = Target::parse(argument, cwd);
        let reason = terminal.then(|| unopenable(argument, &target, cwd));
        match reason.flatten() {
            Some(reason) => refused.push(reason),
            None => targets.push(target),
        }
    }
    (targets, refused)
}

/// Why `target`, read from `argument`, can't be opened, naming it as it was
/// typed.
fn unopenable(argument: &Path, target: &Target, cwd: &Path) -> Option<String> {
    let error = std::fs::metadata(&target.path).err()?;
    // A place in a file that isn't there is told as the file. A link whose
    // own name ends that way is there, whatever it leads to.
    let named = match argument.to_str().map(split_line) {
        Some((file, Some(_)))
            if !file.is_empty() && std::fs::symlink_metadata(&target.path).is_err() =>
        {
            Path::new(file)
        }
        _ => argument,
    };
    let name = named.display();
    Some(match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            if let Some(folder) = missing_folder(named, cwd) {
                format!("The folder {} doesn't exist.", folder.display())
            } else if cwd.join(named).is_symlink() {
                format!("{name} is a link to something that doesn't exist.")
            } else {
                format!("{name} doesn't exist.")
            }
        }
        io::ErrorKind::PermissionDenied => {
            format!("{name} can't be opened. You don't have permission to look in its folder.")
        }
        _ => format!("{name} can't be opened: {error}."),
    })
}

/// The first folder on the way to `named` that doesn't exist, counting
/// `named` itself when a trailing slash says it is one.
fn missing_folder<'a>(named: &'a Path, cwd: &Path) -> Option<&'a Path> {
    let is_folder = named.as_os_str().as_bytes().ends_with(b"/");
    named
        .ancestors()
        .skip(usize::from(!is_folder))
        .filter(|folder| !folder.as_os_str().is_empty())
        .filter(|folder| {
            std::fs::symlink_metadata(cwd.join(folder.components().as_path()))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
        .last()
        .map(|folder| folder.components().as_path())
}

/// What a launch that handed over `paths` says in the terminal it was typed
/// in: otherwise it returns at once with nothing to show for it. A script or
/// a file manager is told nothing.
pub const fn handed_over_note(paths: bool, terminal: bool) -> Option<&'static str> {
    if paths && terminal {
        Some(
            "Opened in the ceditor window that's already open. With --wait it opens in a window of its own, and the command returns when that closes.",
        )
    } else {
        None
    }
}

/// What a later launch asks of the running editor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Request {
    /// Changes only with a change the running editor couldn't read as meant.
    version: u32,
    pub targets: Vec<Target>,
    /// The desktop's token for raising the window, which a compositor such
    /// as niri requires before it moves focus to another application.
    pub activation_token: Option<String>,
    /// Whether the launcher understands a `"working"` line while the open
    /// window resolves files before committing or declining the handoff.
    #[serde(default)]
    progress: bool,
}

/// Fields an older editor doesn't know are ignored and missing ones take
/// their defaults, so adding one needs no new version.
const PROTOCOL_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const MAX_REPLY_BYTES: u64 = 4096;
const MAX_CONCURRENT_HANDOFFS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the socket waits for the window to dequeue a request before
/// treating it as unanswered and closing the connection.
const ANSWER_PATIENCE: Duration = Duration::from_secs(2);
/// How long a launcher waits once the window reports it is working on
/// placing the files (for example, while restoring saved tabs or resolving
/// paths off the event loop).
const OPEN_PATIENCE: Duration = Duration::from_secs(30);
/// How long a launch waits for an editor that holds the lease to answer: it
/// binds its socket right after taking the lease, before it opens a window,
/// so only one that is starting or closing takes any time at all.
const FORWARD_PATIENCE: Duration = Duration::from_secs(3);
const FORWARD_RETRY: Duration = Duration::from_millis(50);
/// How long a launch waits on an editor that is closing, which may be
/// asking about unsaved files: it either closes, and this launch takes its
/// place, or stays open and takes the request.
const CLOSING_PATIENCE: Duration = Duration::from_secs(30);
const CLOSING_RETRY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy)]
struct Patience {
    io: Duration,
    answer: Duration,
    open: Duration,
    forward: Duration,
    forward_retry: Duration,
    closing: Duration,
    closing_retry: Duration,
}

impl Patience {
    const PRODUCTION: Self = Self {
        io: IO_TIMEOUT,
        answer: ANSWER_PATIENCE,
        open: OPEN_PATIENCE,
        forward: FORWARD_PATIENCE,
        forward_retry: FORWARD_RETRY,
        closing: CLOSING_PATIENCE,
        closing_retry: CLOSING_RETRY,
    };
}

impl Request {
    pub fn new(targets: Vec<Target>, activation_token: Option<String>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            targets,
            activation_token,
            progress: true,
        }
    }

    /// For a launch from the desktop: the Wayland activation token its
    /// launcher passed on. X11's startup ID is not one.
    pub fn from_environment(targets: Vec<Target>) -> Self {
        let token = std::env::var("XDG_ACTIVATION_TOKEN")
            .ok()
            .filter(|token| !token.is_empty());
        Self::new(targets, token)
    }
}

/// Lifecycle of a single-instance handoff shared between the socket handler
/// and the UI thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffState {
    /// Enqueued in the UI channel, not yet dequeued by the window.
    Queued,
    /// Dequeued by the window, which is restoring saved tabs or resolving
    /// targets before placing them.
    Working,
    /// Placed synchronously into the window's tabs (or raised immediately
    /// when empty); the launcher may exit.
    Committed,
    /// Turned down while closing, or dropped before placement; the launcher
    /// waits to take over or retry.
    Declined,
    /// Timed out waiting on the window, or the launcher disconnected; the
    /// window must drop this handoff without placing tabs.
    TimedOut,
}

#[derive(Debug)]
struct HandoffInner {
    state: Mutex<HandoffState>,
    changed: Condvar,
}

impl HandoffInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(HandoffState::Queued),
            changed: Condvar::new(),
        }
    }

    fn state(&self) -> HandoffState {
        *self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn begin(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match *state {
            HandoffState::Queued => {
                *state = HandoffState::Working;
                self.changed.notify_all();
                true
            }
            HandoffState::Working => true,
            HandoffState::Committed | HandoffState::Declined | HandoffState::TimedOut => false,
        }
    }

    fn commit(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match *state {
            HandoffState::Queued | HandoffState::Working => {
                *state = HandoffState::Committed;
                self.changed.notify_all();
                true
            }
            HandoffState::Committed | HandoffState::Declined | HandoffState::TimedOut => false,
        }
    }

    fn decline(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*state, HandoffState::Queued | HandoffState::Working) {
            *state = HandoffState::Declined;
            self.changed.notify_all();
        }
    }

    /// Waits while the state equals `waiting_on`, up to `deadline`. If the
    /// deadline expires while still in `waiting_on`, atomically transitions to
    /// `TimedOut` unless another state already won the race.
    fn wait_past_or_timeout(&self, waiting_on: HandoffState, deadline: Instant) -> HandoffState {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while *state == waiting_on {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                *state = HandoffState::TimedOut;
                self.changed.notify_all();
                return HandoffState::TimedOut;
            };
            let (next, result) = self
                .changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner());
            state = next;
            if *state == waiting_on && result.timed_out() {
                *state = HandoffState::TimedOut;
                self.changed.notify_all();
                return HandoffState::TimedOut;
            }
        }
        *state
    }

    /// Marks the handoff timed out if it has not yet reached a terminal state,
    /// for example when the launcher disconnects before placement.
    fn abandon_if_pending(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(*state, HandoffState::Queued | HandoffState::Working) {
            *state = HandoffState::TimedOut;
            self.changed.notify_all();
        }
    }
}

#[derive(Debug)]
struct HandoffGuard {
    inner: Arc<HandoffInner>,
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        self.inner.decline();
    }
}

/// Observes a [`Handoff`]'s state transitions from the socket handler (or
/// unit tests).
#[derive(Debug, Clone)]
pub struct HandoffObserver {
    inner: Arc<HandoffInner>,
}

impl HandoffObserver {
    #[cfg(test)]
    pub fn state(&self) -> HandoffState {
        self.inner.state()
    }

    #[cfg(test)]
    pub fn timeout_now(&self) {
        self.inner.abandon_if_pending();
    }
}

/// A later launch's request, which the window accepts once its targets are
/// placed, or turns down while it closes so the launch can wait to take its
/// place.
#[derive(Debug, Clone)]
pub struct Handoff {
    pub request: Request,
    guard: Arc<HandoffGuard>,
}

impl Handoff {
    /// `request`, and an observer for its lifecycle transitions.
    pub fn new(request: Request) -> (Self, HandoffObserver) {
        let inner = Arc::new(HandoffInner::new());
        let observer = HandoffObserver {
            inner: Arc::clone(&inner),
        };
        let handoff = Self {
            request,
            guard: Arc::new(HandoffGuard { inner }),
        };
        (handoff, observer)
    }

    /// Marks this handoff as actively being worked on by the open window
    /// (restoring tabs or resolving paths off the event loop). Returns `false`
    /// if the launcher already timed out or disconnected.
    pub fn begin(&self) -> bool {
        self.guard.inner.begin()
    }

    /// Whether this handoff is still waiting on the window (`Queued` or
    /// `Working`), as opposed to already committed, declined, or timed out.
    pub fn is_live(&self) -> bool {
        matches!(
            self.guard.inner.state(),
            HandoffState::Queued | HandoffState::Working
        )
    }

    /// Commits the handoff so the waiting launcher receives `"ok"` and exits.
    /// Returns `false` if the handoff already timed out or was declined, in
    /// which case the window must not place its targets.
    pub fn commit(&self) -> bool {
        self.guard.inner.commit()
    }

    /// Turns down the handoff so the waiting launcher receives `"closing"` and
    /// waits to take over or retry.
    pub fn decline(&self) {
        self.guard.inner.decline();
    }
}

/// How this process runs, decided before it opens a window.
pub enum Launch {
    /// The running editor took the request; this process has nothing to do.
    Forwarded,
    Run(Instance),
}

/// A running editor's part in the single-instance arrangement.
pub struct Instance {
    /// Held for the process's life. Dropping it removes the socket, then
    /// releases the lease, so a launch never finds this editor's socket
    /// without its lease.
    _lease: Option<Lease>,
    /// Whether this editor restores and saves the saved tabs.
    pub owns_session: bool,
    /// Later launches' requests, while this editor holds the lease.
    pub requests: Option<async_channel::Receiver<Handoff>>,
    /// Why this editor runs apart from the one that keeps the saved tabs.
    pub notice: Option<String>,
}

impl Instance {
    /// No lease to take or socket to listen on, as without a runtime
    /// directory: the editor behaves as it did before there was either.
    fn unmanaged() -> Self {
        Self {
            _lease: None,
            owns_session: true,
            requests: None,
            notice: None,
        }
    }

    /// A window the reader asked to keep apart, which has nothing to
    /// explain.
    fn apart() -> Self {
        Self {
            _lease: None,
            owns_session: false,
            requests: None,
            notice: None,
        }
    }

    fn guest(notice: String) -> Self {
        Self {
            _lease: None,
            owns_session: false,
            requests: None,
            notice: Some(notice),
        }
    }
}

struct Lease {
    socket: Option<PathBuf>,
    _lock: OwnedLock,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // The serve thread may still be blocked in accept; removing the name
        // is enough, since nothing can connect to it afterwards, and the
        // thread ends with the process.
        if let Some(socket) = &self.socket {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Where the lease and socket of the editor that uses `settings` are.
struct Endpoint {
    lock: PathBuf,
    socket: PathBuf,
}

impl Endpoint {
    fn new(runtime: &Path, product: &str, settings: &Path) -> Self {
        let directory = settings.parent().unwrap_or(settings);
        // One directory reached by two names is still one editor's.
        let directory = std::fs::canonicalize(directory).unwrap_or_else(|_| directory.into());
        // FNV-1a: stable across builds, so editors of different versions
        // agree on the name, which std's hasher does not promise.
        let hash = directory
            .as_os_str()
            .as_bytes()
            .iter()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
        let stem = format!("{product}.{hash:016x}");
        Self {
            lock: runtime.join(format!("{stem}.lock")),
            socket: runtime.join(format!("{stem}.sock")),
        }
    }
}

/// How a launch relates to the editor already using its settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Hands its paths to that editor, or becomes it.
    Join,
    /// Opens a window of its own, which keeps the saved tabs only when no
    /// other editor does, as a review alert's window does.
    Alongside,
    /// Opens a window of its own that never keeps the saved tabs or takes
    /// later launches' paths, as `--new-instance` does.
    Apart,
}

/// Hands `request` to the editor already using `settings`, or prepares this
/// process to be that editor, as `mode` asks.
pub fn start(product: &str, settings: &Path, request: &Request, mode: Mode) -> Launch {
    match cagents::instance::runtime_directory() {
        Ok(runtime) => start_in(&runtime, product, settings, request, mode),
        Err(_) => Launch::Run(Instance::unmanaged()),
    }
}

fn start_in(
    runtime: &Path,
    product: &str,
    settings: &Path,
    request: &Request,
    mode: Mode,
) -> Launch {
    start_in_with_patience(
        runtime,
        product,
        settings,
        request,
        mode,
        Patience::PRODUCTION,
    )
}

fn start_in_with_patience(
    runtime: &Path,
    product: &str,
    settings: &Path,
    request: &Request,
    mode: Mode,
    patience: Patience,
) -> Launch {
    if mode == Mode::Apart {
        return Launch::Run(Instance::apart());
    }
    let endpoint = Endpoint::new(runtime, product, settings);
    let mut waiting_noted = false;
    let mut working_recovery_used = false;
    let started = Instant::now();
    let mut deadline = started + patience.forward;
    loop {
        match try_lease(&endpoint.lock) {
            Ok(Some(lock)) => {
                return Launch::Run(serve_with_patience(lock, &endpoint.socket, patience));
            }
            Ok(None) => {}
            // A lease nobody can take can't be held by anyone either.
            Err(error) => {
                tracing::warn!(lock = %endpoint.lock.display(), %error, "can't take the editor lease");
                return Launch::Run(Instance::unmanaged());
            }
        }
        if mode == Mode::Alongside {
            return Launch::Run(Instance::apart());
        }
        let attempt_started = Instant::now();
        let (retry, closing) = match forward_with_patience(&endpoint.socket, request, patience) {
            Ok(()) => return Launch::Forwarded,
            Err(ForwardFailure {
                refusal: Refusal::Closing,
                ..
            }) => {
                if !waiting_noted {
                    waiting_noted = true;
                    eprintln!("Waiting for the open ceditor window to finish closing…");
                    deadline = deadline.max(Instant::now() + patience.closing);
                }
                (patience.closing_retry, true)
            }
            Err(ForwardFailure {
                refusal: Refusal::Declined(reason),
                ..
            }) => {
                tracing::warn!(%reason, "the open editor refused this launch");
                return Launch::Run(Instance::guest(format!(
                    "The open ceditor window turned this launch down ({reason}), so this one opened separately and its tabs won't be reopened next time."
                )));
            }
            // Starting: its socket is coming. Or closing/crashed: the lease is
            // about to come free.
            Err(ForwardFailure {
                refusal: Refusal::Unreachable(error),
                saw_working,
            }) => {
                if saw_working
                    && !working_recovery_used
                    && attempt_started.elapsed() < patience.open
                {
                    working_recovery_used = true;
                    deadline = deadline.max(Instant::now() + patience.forward);
                }
                if Instant::now() >= deadline {
                    tracing::warn!(socket = %endpoint.socket.display(), %error, "the open editor didn't answer");
                }
                (patience.forward_retry, false)
            }
        };
        if Instant::now() >= deadline {
            if let Ok(Some(lock)) = try_lease(&endpoint.lock) {
                return Launch::Run(serve_with_patience(lock, &endpoint.socket, patience));
            }
            let notice = if closing {
                "The open ceditor window is still closing, so this one opened separately and its tabs won't be reopened next time."
            } else {
                "The open ceditor window didn't answer, so this one opened separately and its tabs won't be reopened next time."
            };
            return Launch::Run(Instance::guest(notice.into()));
        }
        std::thread::sleep(retry);
    }
}

/// Takes the lease, or `None` while another editor holds it.
fn try_lease(path: &Path) -> io::Result<Option<OwnedLock>> {
    match cagents::instance::owned_lock(path, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

/// Listens for later launches. Without a socket the editor still keeps the
/// saved tabs: later launches then wait, give up, and open separately.
fn serve_with_patience(lock: OwnedLock, socket: &Path, patience: Patience) -> Instance {
    let (sender, receiver) = async_channel::bounded(16);
    let listener = bind(socket).and_then(|listener| {
        std::thread::Builder::new()
            .name("ceditor-launch".into())
            .spawn(move || accept_requests(listener, sender, patience))
    });
    if let Err(error) = &listener {
        tracing::warn!(socket = %socket.display(), %error, "later launches can't reach this editor");
    }
    let bound = listener.is_ok();
    Instance {
        _lease: Some(Lease {
            socket: bound.then(|| socket.to_path_buf()),
            _lock: lock,
        }),
        owns_session: true,
        requests: bound.then_some(receiver),
        notice: None,
    }
}

fn bind(socket: &Path) -> io::Result<UnixListener> {
    // The lease is held, so a socket left here belongs to an editor that
    // has exited without removing it.
    match std::fs::symlink_metadata(socket) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(socket)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the editor's socket path is taken by something else",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    cagents::descriptor::with_socket_address(socket, |address| {
        let listener = cagents::descriptor::bind(address)?;
        // Owner only: whoever can connect can open files in this editor.
        std::fs::set_permissions(address, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(listener)
    })
}

const WORKING: &str = "working";
const CLOSING: &str = "closing";

struct HandlerSlot {
    active: Arc<AtomicUsize>,
}

impl HandlerSlot {
    fn try_acquire(active: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = active.load(Ordering::Relaxed);
        loop {
            if current >= MAX_CONCURRENT_HANDOFFS {
                return None;
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for HandlerSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_requests(
    listener: UnixListener,
    requests: async_channel::Sender<Handoff>,
    patience: Patience,
) {
    let active = Arc::new(AtomicUsize::new(0));
    while let Ok((stream, _)) = cagents::descriptor::accept(&listener) {
        let Some(slot) = HandlerSlot::try_acquire(&active) else {
            // Over capacity: closing the stream lets the launcher retry.
            continue;
        };
        let requests = requests.clone();
        let _ = std::thread::Builder::new()
            .name("ceditor-handoff".into())
            .spawn(move || {
                let _slot = slot;
                handle_connection(stream, &requests, patience);
            });
    }
}

fn handle_connection(
    stream: UnixStream,
    requests: &async_channel::Sender<Handoff>,
    patience: Patience,
) {
    let _ = stream.set_read_timeout(Some(patience.io));
    let _ = stream.set_write_timeout(Some(patience.io));
    let request = match read_request(&stream) {
        Ok(request) => request,
        Err(error) => {
            let _ = writeln!(&stream, "error: {error}");
            return;
        }
    };
    let supports_progress = request.progress;
    let (handoff, observer) = Handoff::new(request);
    match requests.try_send(handoff) {
        Ok(()) => {}
        Err(async_channel::TrySendError::Closed(_)) => {
            let _ = writeln!(&stream, "{CLOSING}");
            return;
        }
        Err(async_channel::TrySendError::Full(_)) => {
            // Queue is full (likely a stalled UI): drop the connection so the
            // launcher retries or opens separately rather than blocking here.
            return;
        }
    }

    let answer_deadline = Instant::now() + patience.answer;
    let mut state = observer
        .inner
        .wait_past_or_timeout(HandoffState::Queued, answer_deadline);
    if state == HandoffState::Working {
        if supports_progress {
            if writeln!(&stream, "{WORKING}").is_err() {
                observer.inner.abandon_if_pending();
                return;
            }
            state = observer
                .inner
                .wait_past_or_timeout(HandoffState::Working, Instant::now() + patience.open);
        } else {
            // Older launcher only reads one line within ANSWER_PATIENCE + IO_TIMEOUT.
            state = observer
                .inner
                .wait_past_or_timeout(HandoffState::Working, answer_deadline);
        }
    }
    match state {
        HandoffState::Committed => {
            let _ = writeln!(&stream, "ok");
        }
        HandoffState::Declined => {
            let _ = writeln!(&stream, "{CLOSING}");
        }
        // Timed out: close without writing "ok" so the launcher never assumes
        // placement succeeded.
        HandoffState::TimedOut | HandoffState::Queued | HandoffState::Working => {}
    }
}

fn read_request(stream: &UnixStream) -> io::Result<Request> {
    let mut line = Vec::new();
    BufReader::new(stream.take(MAX_REQUEST_BYTES + 1)).read_until(b'\n', &mut line)?;
    if line.len() as u64 > MAX_REQUEST_BYTES || line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the request was cut short or too large",
        ));
    }
    let request: Request = serde_json::from_slice(&line)?;
    if request.version != PROTOCOL_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "this editor reads requests of version {PROTOCOL_VERSION}, not {}",
                request.version
            ),
        ));
    }
    Ok(request)
}

/// Why the running editor didn't take a request.
#[derive(Debug)]
enum Refusal {
    /// It is closing; it takes the request if the closing is cancelled.
    Closing,
    /// It read the request and turned it down for good.
    Declined(String),
    /// It couldn't be reached, or didn't answer.
    Unreachable(io::Error),
}

#[derive(Debug)]
struct ForwardFailure {
    refusal: Refusal,
    saw_working: bool,
}

fn forward_with_patience(
    socket: &Path,
    request: &Request,
    patience: Patience,
) -> Result<(), ForwardFailure> {
    let mut saw_working = false;
    let mut exchange = || -> io::Result<String> {
        let stream = cagents::descriptor::with_socket_address(socket, |address| {
            cagents::descriptor::connect_settled(address)
        })?;
        stream.set_read_timeout(Some(patience.answer + patience.io))?;
        stream.set_write_timeout(Some(patience.io))?;
        let mut message = serde_json::to_vec(request)?;
        message.push(b'\n');
        (&stream).write_all(&message)?;
        let mut reader = BufReader::new((&stream).take(MAX_REPLY_BYTES));
        let mut reply = String::new();
        reader.read_line(&mut reply)?;
        if reply.trim_end() == WORKING {
            saw_working = true;
            stream.set_read_timeout(Some(patience.open + patience.io))?;
            reply.clear();
            reader.read_line(&mut reply)?;
        }
        Ok(reply)
    };
    let reply = exchange().map_err(|error| ForwardFailure {
        refusal: Refusal::Unreachable(error),
        saw_working,
    })?;
    let refusal = match reply.trim_end() {
        "ok" => return Ok(()),
        CLOSING => Refusal::Closing,
        "" => Refusal::Unreachable(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the editor closed the connection",
        )),
        WORKING => Refusal::Unreachable(io::Error::new(
            io::ErrorKind::InvalidData,
            "the editor sent an unexpected progress line",
        )),
        reply => Refusal::Declined(reply.strip_prefix("error: ").unwrap_or(reply).to_owned()),
    };
    Err(ForwardFailure {
        refusal,
        saw_working,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn runtime() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            directory.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        directory
    }

    fn run(launch: Launch) -> Instance {
        match launch {
            Launch::Run(instance) => instance,
            Launch::Forwarded => panic!("the launch was forwarded"),
        }
    }

    #[test]
    fn only_a_person_who_named_something_is_told_where_it_opened() {
        assert!(handed_over_note(true, true).unwrap().contains("--wait"));
        for (paths, terminal) in [(true, false), (false, true), (false, false)] {
            assert_eq!(handed_over_note(paths, terminal), None);
        }
    }

    /// What `find_targets` refuses of `arguments`, none of them opening.
    fn refused(cwd: &Path, arguments: &[&str]) -> Vec<String> {
        let arguments: Vec<PathBuf> = arguments.iter().map(PathBuf::from).collect();
        let (targets, refused) = find_targets(&arguments, cwd, true);
        assert!(targets.is_empty());
        refused
    }

    #[test]
    fn a_missing_path_is_told_and_the_others_still_open() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::write(cwd.join("app.rs"), "").unwrap();
        std::fs::write(cwd.join("log:12"), "").unwrap();
        std::fs::create_dir(cwd.join("src")).unwrap();
        let arguments = ["app.rs:3", "app.sr", "log:12", "src"].map(PathBuf::from);
        let (targets, refused) = find_targets(&arguments, cwd, true);
        assert_eq!(refused, ["app.sr doesn't exist."]);
        assert_eq!(
            targets
                .iter()
                .map(|target| (target.path.clone(), target.line.map(|at| at.line)))
                .collect::<Vec<_>>(),
            [
                (cwd.join("app.rs"), Some(3)),
                (cwd.join("log:12"), None),
                (cwd.join("src"), None),
            ]
        );
        assert_eq!(find_targets(&[], cwd, true), (Vec::new(), Vec::new()));
    }

    /// A file manager has no terminal to read a refusal in.
    #[test]
    fn without_a_terminal_a_missing_path_is_left_for_the_window_to_tell() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::write(cwd.join("app.rs"), "").unwrap();
        let arguments = ["gone.rs", "app.rs"].map(PathBuf::from);
        let paths = |terminal| {
            let (targets, refused) = find_targets(&arguments, cwd, terminal);
            let paths: Vec<PathBuf> = targets.into_iter().map(|target| target.path).collect();
            (paths, refused.len())
        };
        assert_eq!(
            paths(false),
            (vec![cwd.join("gone.rs"), cwd.join("app.rs")], 0)
        );
        assert_eq!(paths(true), (vec![cwd.join("app.rs")], 1));
    }

    #[test]
    fn a_missing_path_is_named_as_it_was_typed_or_as_the_folder_that_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::create_dir(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("app.rs"), "").unwrap();
        let absolute = cwd.join("gone.rs").display().to_string();
        let absolute_told = format!("{absolute} doesn't exist.");
        for (argument, told) in [
            ("missing.rs", "missing.rs doesn't exist."),
            // The place isn't part of the name, but a colon can be.
            ("missing.rs:12:3", "missing.rs doesn't exist."),
            ("notes: today", "notes: today doesn't exist."),
            ("src/missing.rs", "src/missing.rs doesn't exist."),
            ("app.rs/inner", "app.rs/inner doesn't exist."),
            ("lib/deep/a.rs", "The folder lib doesn't exist."),
            ("src/new/a.rs:4", "The folder src/new doesn't exist."),
            ("src/new/", "The folder src/new doesn't exist."),
            (absolute.as_str(), absolute_told.as_str()),
        ] {
            assert_eq!(refused(cwd, &[argument]), [told], "{argument}");
        }
        assert_eq!(
            refused(cwd, &["one", "two"]),
            ["one doesn't exist.", "two doesn't exist."]
        );
    }

    #[test]
    fn a_link_that_leads_nowhere_is_told_as_a_link() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        for link in ["link", "link:12", "folder"] {
            std::os::unix::fs::symlink("nowhere", cwd.join(link)).unwrap();
        }
        for (argument, told) in [
            ("link", "link is a link to something that doesn't exist."),
            ("link:7", "link is a link to something that doesn't exist."),
            (
                "link:12",
                "link:12 is a link to something that doesn't exist.",
            ),
            // The link is there, so it isn't told as a missing folder.
            ("folder/a.rs", "folder/a.rs doesn't exist."),
        ] {
            assert_eq!(refused(cwd, &[argument]), [told], "{argument}");
        }
    }

    #[test]
    fn a_path_that_cannot_be_looked_at_is_not_called_missing() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        let locked = cwd.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.rs"), "").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root looks anywhere.
        if std::fs::metadata(locked.join("a.rs")).is_err() {
            let told =
                "locked/a.rs can't be opened. You don't have permission to look in its folder.";
            assert_eq!(refused(cwd, &["locked/a.rs"]), [told]);
            assert_eq!(refused(cwd, &["locked/a.rs:3"]), [told]);
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_place_after_a_file_name_is_read_only_when_the_whole_name_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path();
        std::fs::write(cwd.join("app.rs"), "").unwrap();
        std::fs::write(cwd.join("log:12"), "").unwrap();
        let parse = |argument: &str| Target::parse(Path::new(argument), cwd);
        assert_eq!(
            parse("app.rs:42:7"),
            Target {
                path: cwd.join("app.rs"),
                line: Some(LineTarget {
                    line: 42,
                    column: Some(7)
                }),
            }
        );
        assert_eq!(parse("app.rs:42").line.map(|at| at.line), Some(42));
        // A file whose name ends in digits after a colon is that file.
        assert_eq!(
            parse("log:12"),
            Target {
                path: cwd.join("log:12"),
                line: None
            }
        );
        // Nothing to split it from: the missing path is reported as named.
        assert_eq!(
            parse("missing.rs:3"),
            Target {
                path: cwd.join("missing.rs:3"),
                line: None
            }
        );
        assert_eq!(
            parse("/elsewhere/a.rs"),
            Target {
                path: "/elsewhere/a.rs".into(),
                line: None
            }
        );
    }

    #[test]
    fn requests_carry_paths_that_are_not_text() {
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/\xffname".to_vec()));
        let request = Request::new(
            vec![Target {
                path,
                line: Some(LineTarget {
                    line: 3,
                    column: None,
                }),
            }],
            Some("token".into()),
        );
        let encoded = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            serde_json::from_slice::<Request>(&encoded).unwrap(),
            request
        );
    }

    #[test]
    fn a_second_launch_hands_its_files_to_the_first_and_a_separate_one_keeps_them() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let request = |name: &str| {
            Request::new(
                vec![Target {
                    path: PathBuf::from("/project").join(name),
                    line: None,
                }],
                None,
            )
        };
        let first = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request("a"),
            Mode::Join,
        ));
        assert!(first.owns_session && first.notice.is_none());
        let requests = first.requests.clone().unwrap();

        let second = request("b");
        let answering = answer(requests.clone(), true);
        assert!(matches!(
            start_in(runtime.path(), "ceditor", settings, &second, Mode::Join),
            Launch::Forwarded
        ));
        assert_eq!(answering.join().unwrap(), vec![second]);

        let separate = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request("c"),
            Mode::Alongside,
        ));
        assert!(!separate.owns_session && separate.requests.is_none());
        assert!(requests.try_recv().is_err());

        // Another settings directory is another editor.
        let other = run(start_in(
            runtime.path(),
            "ceditor",
            Path::new("/fixture/ceditor/settings.toml"),
            &request("d"),
            Mode::Join,
        ));
        assert!(other.owns_session && other.requests.is_some());

        // Once the first exits, the next launch takes its place, past the
        // socket the first left behind.
        drop(first);
        drop(requests);
        let endpoint = Endpoint::new(runtime.path(), "ceditor", settings);
        UnixListener::bind(&endpoint.socket).unwrap();
        let next = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request("e"),
            Mode::Join,
        ));
        assert!(next.owns_session && next.requests.is_some());
        drop(next);

        // A window kept apart never takes the lease, even when it is free,
        // while one alongside takes it then.
        let apart = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request("f"),
            Mode::Apart,
        ));
        assert!(!apart.owns_session && apart.requests.is_none() && apart.notice.is_none());
        let alongside = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request("g"),
            Mode::Alongside,
        ));
        assert!(alongside.owns_session && alongside.requests.is_some());
    }

    #[test]
    fn a_request_the_editor_cannot_read_is_refused_with_its_reason() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let first = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
        ));
        let endpoint = Endpoint::new(runtime.path(), "ceditor", settings);
        let mut newer = Request::new(Vec::new(), None);
        newer.version = PROTOCOL_VERSION + 1;
        let Err(ForwardFailure {
            refusal: Refusal::Declined(reason),
            ..
        }) = forward_with_patience(&endpoint.socket, &newer, Patience::PRODUCTION)
        else {
            panic!("a newer request was not declined");
        };
        assert!(reason.contains("version"), "{reason}");
        assert!(first.requests.unwrap().try_recv().is_err());
    }

    const FAST_PATIENCE: Patience = Patience {
        io: Duration::from_millis(500),
        answer: Duration::from_millis(120),
        open: Duration::from_millis(400),
        forward: Duration::from_millis(260),
        forward_retry: Duration::from_millis(15),
        closing: Duration::from_millis(600),
        closing_retry: Duration::from_millis(20),
    };

    /// Answers the first request on `requests`, committing or declining it,
    /// and returns what it was asked.
    fn answer(
        requests: async_channel::Receiver<Handoff>,
        take: bool,
    ) -> std::thread::JoinHandle<Vec<Request>> {
        std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            let request = handoff.request.clone();
            if take {
                assert!(handoff.commit());
            } else {
                handoff.decline();
            }
            vec![request]
        })
    }

    #[test]
    fn a_launch_waits_out_a_closing_editor_and_takes_its_place() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let request = Request::new(Vec::new(), None);
        let first = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
        ));
        let requests = first.requests.clone().unwrap();
        // The window turns the launch down while it closes, then exits.
        let closing = std::thread::spawn(move || {
            requests.recv_blocking().unwrap().decline();
            drop(first);
            requests
        });
        let next = run(start_in(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
        ));
        assert!(next.owns_session && next.notice.is_none());
        drop(closing.join().unwrap());

        // A closing cancelled takes the next attempt.
        let requests = next.requests.clone().unwrap();
        let cancelled = std::thread::spawn(move || {
            requests.recv_blocking().unwrap().decline();
            let handoff = requests.recv_blocking().unwrap();
            assert!(handoff.commit());
            handoff.request
        });
        assert!(matches!(
            start_in(runtime.path(), "ceditor", settings, &request, Mode::Join),
            Launch::Forwarded
        ));
        assert_eq!(cancelled.join().unwrap(), request);
    }

    #[test]
    fn an_unanswered_handoff_never_replies_ok_and_rejects_late_placement() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let request = Request::new(Vec::new(), None);
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();

        // Nobody dequeues from `requests`: the launcher must NOT get "ok",
        // and must instead open a guest window after FORWARD_PATIENCE.
        let guest = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
            FAST_PATIENCE,
        ));
        assert!(!guest.owns_session);
        assert!(
            guest
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("didn't answer")),
            "{:?}",
            guest.notice
        );

        // When the stalled window finally dequeues the timed-out handoffs,
        // `begin()` and `commit()` both return `false` so no duplicate tabs open.
        let mut drained = 0;
        while let Ok(stale) = requests.try_recv() {
            drained += 1;
            assert!(!stale.is_live());
            assert!(!stale.begin());
            assert!(!stale.commit());
        }
        assert!(drained >= 1);
    }

    #[test]
    fn working_handoff_waits_for_commit_or_declines_on_close_and_hands_over_lease() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let request = Request::new(
            vec![Target {
                path: PathBuf::from("/project/late.rs"),
                line: None,
            }],
            None,
        );
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();

        // 1. Working past ANSWER_PATIENCE, then committing, succeeds.
        let committed_at = Arc::new(Mutex::new(None::<Instant>));
        let committed_at_worker = Arc::clone(&committed_at);
        let worker = std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            assert!(handoff.begin());
            std::thread::sleep(FAST_PATIENCE.answer + Duration::from_millis(60));
            *committed_at_worker.lock().unwrap() = Some(Instant::now());
            assert!(handoff.commit());
            requests
        });
        assert!(matches!(
            start_in_with_patience(
                runtime.path(),
                "ceditor",
                settings,
                &request,
                Mode::Join,
                FAST_PATIENCE,
            ),
            Launch::Forwarded
        ));
        let finished = Instant::now();
        let committed = committed_at.lock().unwrap().unwrap();
        assert!(finished >= committed, "launcher returned before commit");
        let requests = worker.join().unwrap();

        // 2. Working, then declined because the user confirmed closing ->
        // launcher takes over the session lease with no warning notice.
        let closing = std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            assert!(handoff.begin());
            std::thread::sleep(Duration::from_millis(40));
            handoff.decline();
            drop(first);
            requests
        });
        let next = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
            FAST_PATIENCE,
        ));
        assert!(next.owns_session && next.notice.is_none());
        drop(closing.join().unwrap());

        // 3. Working, then Handoff dropped without explicit decline (e.g.
        // Editor unwind/drop) -> HandoffGuard declines with "closing" and the
        // launcher acquires the lease once the owner exits.
        let requests = next.requests.clone().unwrap();
        let dropping = std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            assert!(handoff.begin());
            std::thread::sleep(Duration::from_millis(40));
            drop(handoff);
            drop(next);
            requests
        });
        let recovered = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &request,
            Mode::Join,
            FAST_PATIENCE,
        ));
        assert!(recovered.owns_session && recovered.notice.is_none());
        drop(dropping.join().unwrap());
    }

    #[test]
    fn working_crash_eof_past_forward_patience_recovers_and_takes_lease() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let endpoint = Endpoint::new(runtime.path(), "ceditor", settings);
        let lock = try_lease(&endpoint.lock).unwrap().unwrap();
        let listener = bind(&endpoint.socket).unwrap();

        // Simulate a peer killed mid-open (SIGKILL): writes "working\n", stays
        // alive past FORWARD_PATIENCE (but under OPEN_PATIENCE), then closes
        // the socket with pure EOF (no "closing") and releases the flock.
        let crashed_peer = std::thread::spawn(move || {
            let (stream, _) = cagents::descriptor::accept(&listener).unwrap();
            let _ = read_request(&stream).unwrap();
            writeln!(&stream, "{WORKING}").unwrap();
            std::thread::sleep(FAST_PATIENCE.forward + Duration::from_millis(40));
            drop(stream);
            drop(listener);
            let _ = std::fs::remove_file(&endpoint.socket);
            drop(lock);
        });

        let recovered = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        assert!(
            recovered.owns_session && recovered.notice.is_none(),
            "crashed peer after working must let launcher recover the lease"
        );
        crashed_peer.join().unwrap();
        drop(recovered);
    }

    #[test]
    fn stuck_working_past_open_patience_opens_guest_without_double_waiting() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();

        // A live UI dequeues and calls begin(), then never commits or declines.
        let stuck = std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            assert!(handoff.begin());
            handoff
        });

        let started = Instant::now();
        let guest = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        let elapsed = started.elapsed();
        assert!(!guest.owns_session);
        assert!(
            guest
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("didn't answer")),
            "{:?}",
            guest.notice
        );
        assert!(
            elapsed < FAST_PATIENCE.open + FAST_PATIENCE.forward,
            "should not wait a second OPEN_PATIENCE (elapsed={elapsed:?})"
        );
        let handoff = stuck.join().unwrap();
        assert!(!handoff.commit());
        drop(first);
    }

    #[test]
    fn concurrent_launches_do_not_head_of_line_block_each_other() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();

        let slow_request = Request::new(
            vec![Target {
                path: PathBuf::from("/project/slow.rs"),
                line: None,
            }],
            None,
        );
        let fast_request = Request::new(
            vec![Target {
                path: PathBuf::from("/project/fast.rs"),
                line: None,
            }],
            None,
        );

        let rt = runtime.path().to_path_buf();
        let slow_req_clone = slow_request.clone();
        let slow_client = std::thread::spawn(move || {
            start_in_with_patience(
                &rt,
                "ceditor",
                settings,
                &slow_req_clone,
                Mode::Join,
                FAST_PATIENCE,
            )
        });

        let slow_handoff = requests.recv_blocking().unwrap();
        assert_eq!(slow_handoff.request, slow_request);
        assert!(slow_handoff.begin());

        // While the first handoff is still Working, a second launch arrives
        // and commits immediately without waiting on the first.
        let rt2 = runtime.path().to_path_buf();
        let fast_req_clone = fast_request.clone();
        let fast_client = std::thread::spawn(move || {
            start_in_with_patience(
                &rt2,
                "ceditor",
                settings,
                &fast_req_clone,
                Mode::Join,
                FAST_PATIENCE,
            )
        });
        let fast_handoff = requests.recv_blocking().unwrap();
        assert_eq!(fast_handoff.request, fast_request);
        assert!(fast_handoff.commit());
        assert!(matches!(fast_client.join().unwrap(), Launch::Forwarded));

        // Now finish the first handoff.
        assert!(slow_handoff.commit());
        assert!(matches!(slow_client.join().unwrap(), Launch::Forwarded));
        drop(first);
    }

    #[test]
    fn older_client_without_progress_flag_never_receives_working_line() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();
        let endpoint = Endpoint::new(runtime.path(), "ceditor", settings);

        let worker = std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            assert!(!handoff.request.progress);
            assert!(handoff.begin());
            std::thread::sleep(Duration::from_millis(25));
            assert!(handoff.commit());
        });

        let stream = cagents::descriptor::with_socket_address(&endpoint.socket, |address| {
            cagents::descriptor::connect_settled(address)
        })
        .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        (&stream)
            .write_all(b"{\"version\":1,\"targets\":[],\"activation_token\":null}\n")
            .unwrap();
        let mut reply = String::new();
        BufReader::new(&stream).read_line(&mut reply).unwrap();
        assert_eq!(reply.trim_end(), "ok");
        worker.join().unwrap();
        drop(first);
    }

    #[test]
    fn closing_the_channel_declines_new_connections_even_with_cloned_receivers() {
        let runtime = runtime();
        let settings = Path::new("/config/ceditor/settings.toml");
        let first = run(start_in_with_patience(
            runtime.path(),
            "ceditor",
            settings,
            &Request::new(Vec::new(), None),
            Mode::Join,
            FAST_PATIENCE,
        ));
        let requests = first.requests.clone().unwrap();
        let _extra_clone = requests.clone();
        let endpoint = Endpoint::new(runtime.path(), "ceditor", settings);

        requests.close();
        let Err(ForwardFailure {
            refusal: Refusal::Closing,
            ..
        }) = forward_with_patience(
            &endpoint.socket,
            &Request::new(Vec::new(), None),
            FAST_PATIENCE,
        )
        else {
            panic!("a closed channel must immediately reply closing");
        };
        drop(first);
    }
}
