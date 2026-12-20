//! One editor per settings directory.
//!
//! The first `ceditor` holds a lease on its settings directory's saved tabs
//! and listens on a socket beside it. A later launch hands its paths, with
//! any `FILE:LINE` place and the desktop's activation token, to that editor
//! and exits, so the two never restore and save the same session or keep
//! two buffers of one file. `--new-instance` opens an editor apart from it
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
    sync::mpsc,
    time::{Duration, Instant},
};

/// A line, and optionally a column on it, counted from one as editors show
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LineTarget {
    pub line: usize,
    pub column: Option<usize>,
}

/// Splits a trailing `:line` or `:line:column` from `raw`. The suffix may be
/// partly typed, as `app.rs:` is on the way to `app.rs:42`: that still
/// names no line, but the colon is not part of the path.
pub fn split_line(raw: &str) -> (&str, Option<LineTarget>) {
    for (index, _) in raw.match_indices(':') {
        let rest = &raw[index + 1..];
        let mut parts = rest.splitn(2, ':');
        let line = parts.next().unwrap_or_default();
        let column = parts.next();
        let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
        if !digits(line) || column.is_some_and(|column| !digits(column)) {
            continue;
        }
        let number = |part: &str| part.parse::<usize>().ok().filter(|&value| value > 0);
        let target = number(line).map(|line| LineTarget {
            line,
            column: column.and_then(number),
        });
        return (&raw[..index], target);
    }
    (raw, None)
}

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

/// What a later launch asks of the running editor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Request {
    /// Changes only with a change the running editor couldn't read as meant.
    version: u32,
    pub targets: Vec<Target>,
    /// The desktop's token for raising the window, which a compositor such
    /// as niri requires before it moves focus to another application.
    pub activation_token: Option<String>,
}

/// Fields an older editor doesn't know are ignored and missing ones take
/// their defaults, so adding one needs no new version.
const PROTOCOL_VERSION: u32 = 1;
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the socket waits for the window to take or turn down a request
/// before taking it as accepted: a busy window still has it queued.
const ANSWER_PATIENCE: Duration = Duration::from_secs(2);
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

impl Request {
    pub fn new(targets: Vec<Target>, activation_token: Option<String>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            targets,
            activation_token,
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

/// A later launch's request, which the window takes, or turns down while it
/// closes so the launch can wait to take its place.
#[derive(Debug, Clone)]
pub struct Handoff {
    pub request: Request,
    answer: mpsc::SyncSender<bool>,
}

impl Handoff {
    /// `request`, and where its answer arrives.
    pub fn new(request: Request) -> (Self, mpsc::Receiver<bool>) {
        let (answer, answered) = mpsc::sync_channel(1);
        (Self { request, answer }, answered)
    }

    pub fn accept(self) -> Request {
        let _ = self.answer.try_send(true);
        self.request
    }

    pub fn decline(self) {
        let _ = self.answer.try_send(false);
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
    if mode == Mode::Apart {
        return Launch::Run(Instance::apart());
    }
    let endpoint = Endpoint::new(runtime, product, settings);
    let mut waiting_noted = false;
    let started = Instant::now();
    let mut deadline = started + FORWARD_PATIENCE;
    loop {
        match try_lease(&endpoint.lock) {
            Ok(Some(lock)) => return Launch::Run(serve(lock, &endpoint.socket)),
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
        let retry = match forward(&endpoint.socket, request) {
            Ok(()) => return Launch::Forwarded,
            Err(Refusal::Closing) => {
                if !waiting_noted {
                    waiting_noted = true;
                    eprintln!("Waiting for the open ceditor window to finish closing…");
                }
                deadline = deadline.max(started + CLOSING_PATIENCE);
                CLOSING_RETRY
            }
            Err(Refusal::Declined(reason)) => {
                tracing::warn!(%reason, "the open editor refused this launch");
                return Launch::Run(Instance::guest(format!(
                    "The open ceditor window turned this launch down ({reason}), so this one opened separately and its tabs won't be reopened next time."
                )));
            }
            // Starting: its socket is coming. Or closing: the lease is
            // about to come free.
            Err(Refusal::Unreachable(error)) => {
                if Instant::now() >= deadline {
                    tracing::warn!(socket = %endpoint.socket.display(), %error, "the open editor didn't answer");
                }
                FORWARD_RETRY
            }
        };
        if Instant::now() >= deadline {
            return Launch::Run(Instance::guest(
                "The open ceditor window didn't answer, so this one opened separately and its tabs won't be reopened next time."
                    .into(),
            ));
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
fn serve(lock: OwnedLock, socket: &Path) -> Instance {
    let (sender, receiver) = async_channel::bounded(16);
    let listener = bind(socket).and_then(|listener| {
        std::thread::Builder::new()
            .name("ceditor-launch".into())
            .spawn(move || accept_requests(listener, sender))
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

const CLOSING: &str = "closing";

fn accept_requests(listener: UnixListener, requests: async_channel::Sender<Handoff>) {
    while let Ok((stream, _)) = cagents::descriptor::accept(&listener) {
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let reply = match read_request(&stream) {
            Ok(request) => {
                let (handoff, answered) = Handoff::new(request);
                match requests.send_blocking(handoff) {
                    Ok(()) => match answered.recv_timeout(ANSWER_PATIENCE) {
                        Ok(true) | Err(mpsc::RecvTimeoutError::Timeout) => "ok".to_owned(),
                        // Turned down, or dropped by a window that has gone.
                        Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => CLOSING.to_owned(),
                    },
                    Err(_) => CLOSING.to_owned(),
                }
            }
            Err(error) => format!("error: {error}"),
        };
        let _ = writeln!(&stream, "{reply}");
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

fn forward(socket: &Path, request: &Request) -> Result<(), Refusal> {
    let exchange = || -> io::Result<String> {
        let stream = cagents::descriptor::with_socket_address(socket, |address| {
            cagents::descriptor::connect_settled(address)
        })?;
        stream.set_read_timeout(Some(ANSWER_PATIENCE + IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut message = serde_json::to_vec(request)?;
        message.push(b'\n');
        (&stream).write_all(&message)?;
        let mut reply = String::new();
        BufReader::new((&stream).take(4096)).read_line(&mut reply)?;
        Ok(reply)
    };
    let reply = exchange().map_err(Refusal::Unreachable)?;
    match reply.trim_end() {
        "ok" => Ok(()),
        CLOSING => Err(Refusal::Closing),
        "" => Err(Refusal::Unreachable(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the editor closed the connection",
        ))),
        reply => Err(Refusal::Declined(
            reply.strip_prefix("error: ").unwrap_or(reply).to_owned(),
        )),
    }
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
        let Err(Refusal::Declined(reason)) = forward(&endpoint.socket, &newer) else {
            panic!("a newer request was not declined");
        };
        assert!(reason.contains("version"), "{reason}");
        assert!(first.requests.unwrap().try_recv().is_err());
    }

    /// Answers the first request on `requests`, taking it or turning it
    /// down, and returns what it was asked.
    fn answer(
        requests: async_channel::Receiver<Handoff>,
        take: bool,
    ) -> std::thread::JoinHandle<Vec<Request>> {
        std::thread::spawn(move || {
            let handoff = requests.recv_blocking().unwrap();
            let request = handoff.request.clone();
            if take {
                handoff.accept();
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
            requests.recv_blocking().unwrap().accept()
        });
        assert!(matches!(
            start_in(runtime.path(), "ceditor", settings, &request, Mode::Join),
            Launch::Forwarded
        ));
        assert_eq!(cancelled.join().unwrap(), request);
    }
}
