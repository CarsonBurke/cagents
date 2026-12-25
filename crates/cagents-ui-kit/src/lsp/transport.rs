//! Child process lifecycle, PATH resolution, and bounded JSON-RPC framing.

use super::*;

/// How a server process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildStop {
    /// Exited on its own after `exit`.
    Exited,
    /// Needed `SIGTERM` to the process group.
    Terminated,
    /// Needed `SIGKILL` to the process group.
    Killed,
    /// The original child identity or final reap could not be confirmed.
    Unconfirmed,
}

/// Shared shutdown authority. Claiming closes publication permanently, and a
/// fallback keeps the lock through its signal so the child owner cannot reap
/// the leader while a claimed numeric signal is still pending.
#[derive(Debug, Default)]
pub(super) struct PublishedGroup(pub(super) Mutex<GroupPublication>);

#[derive(Debug, Default)]
pub(super) enum GroupPublication {
    #[default]
    Empty,
    Live(u32),
    Closed,
}

impl PublishedGroup {
    pub(super) fn publish(&self, group: u32) -> bool {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*state, GroupPublication::Empty) {
            return false;
        }
        *state = GroupPublication::Live(group);
        true
    }

    pub(super) fn claim(&self) -> Option<u32> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match std::mem::replace(&mut *state, GroupPublication::Closed) {
            GroupPublication::Live(group) => Some(group),
            GroupPublication::Empty | GroupPublication::Closed => None,
        }
    }

    pub(super) fn kill(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let GroupPublication::Live(group) =
            std::mem::replace(&mut *state, GroupPublication::Closed)
        {
            // Keep the lock through the syscall. A losing child owner must
            // observe the completed signal before its final wait can reap.
            signal_process_group(group, SIGKILL);
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn current(&self) -> u32 {
        match *self.0.lock().unwrap() {
            GroupPublication::Live(group) => group,
            GroupPublication::Empty | GroupPublication::Closed => 0,
        }
    }
}

/// A spawned server process that leads its own process group.
#[derive(Debug)]
pub(super) struct ChildProcess {
    pub(super) child: tokio::process::Child,
    identity: tokio::io::unix::AsyncFd<OwnedFd>,
    published: Option<Arc<PublishedGroup>>,
    /// Process-group id, captured at spawn because `Child::id` is cleared by
    /// the first successful wait.
    pub(super) process_group: u32,
}

impl ChildProcess {
    /// Capture the original child before publishing it or polling Tokio's
    /// reaping wait. The child still reserves its numeric PID even if exited.
    pub(super) fn new(mut child: tokio::process::Child) -> io::Result<Self> {
        let process_group = child
            .id()
            .ok_or_else(|| io::Error::other("Child already reaped"))?;
        // This is our freshly spawned, still-unreaped child, and only `stop`
        // or Tokio's drop reaper ever reaps it. The handle only ever turns
        // readable, and a Darwin kqueue refuses to be watched for writing.
        let identity = cagents::process::identity::unreaped_child_identity(process_group).and_then(
            |identity| {
                tokio::io::unix::AsyncFd::with_interest(identity, tokio::io::Interest::READABLE)
            },
        );
        match identity {
            Ok(identity) => Ok(Self {
                child,
                identity,
                published: None,
                process_group,
            }),
            Err(error) => {
                // No other owner has received this child. Its unreaped leader
                // reserves the original group until Tokio's drop reaper runs.
                signal_process_group(process_group, SIGKILL);
                if let Err(cleanup) = child.start_kill() {
                    return Err(io::Error::new(
                        error.kind(),
                        format!("{error}; child cleanup is unconfirmed: {cleanup}"),
                    ));
                }
                Err(error)
            }
        }
    }

    pub(super) fn publish(&mut self, published: Arc<PublishedGroup>) -> bool {
        if !published.publish(self.process_group) {
            return false;
        }
        self.published = Some(published);
        true
    }

    /// Observe the original child without reaping, so its PID stays reserved
    /// and is never recycled for another child this could observe instead.
    pub(super) fn observed_exit(&self) -> io::Result<bool> {
        // WNOWAIT keeps the zombie reserved until all group signals are
        // finished.
        cagents::process::identity::child_exit_status(
            self.identity.get_ref(),
            self.process_group,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
        .map(|status| status.is_some())
    }

    /// Give the child time to exit, end its original group, then reap it.
    /// Taking the published id is a claim against other shutdown callers;
    /// retaining the unreaped leader additionally reserves the kernel ID.
    pub(super) async fn stop(mut self, published: &PublishedGroup) -> ChildStop {
        let group = published.claim();
        // Preserve Child::wait's stdin-close behavior without polling its
        // reaping future until all group signals have finished.
        drop(self.child.stdin.take());
        let signal = |number: i32| {
            if let Some(group) = group {
                signal_process_group(group, number);
            }
        };
        let outcome = match self.settled(TERMINATION_GRACE).await {
            Ok(true) => ChildStop::Exited,
            Ok(false) => {
                signal(SIGTERM);
                match self.settled(TERMINATION_GRACE).await {
                    Ok(true) => ChildStop::Terminated,
                    Ok(false) => ChildStop::Killed,
                    Err(error) => {
                        tracing::warn!(%error, "language-server child identity is unconfirmed");
                        return ChildStop::Unconfirmed;
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "language-server child identity is unconfirmed");
                return ChildStop::Unconfirmed;
            }
        };
        // The original leader remains unreaped while ending proc-macro servers
        // and other descendants, even when the leader itself exited promptly.
        signal(SIGKILL);
        if let Err(error) = self.child.wait().await {
            tracing::warn!(%error, "language-server final reap is unconfirmed");
            return ChildStop::Unconfirmed;
        }
        #[cfg(all(test, target_os = "linux"))]
        tests::LSP_AFTER_REAP.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        outcome
    }

    pub(super) async fn settled(&self, grace: Duration) -> io::Result<bool> {
        if self.observed_exit()? {
            return Ok(true);
        }
        // Exit readiness is terminal and never needs clearing. No blocking
        // wait or periodic polling occupies the shared Tokio runtime.
        match tokio::time::timeout(grace, self.identity.readable()).await {
            Ok(Ok(_ready)) => self.observed_exit(),
            Ok(Err(error)) => Err(error),
            Err(_) => Ok(false),
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        // Disarm fallback authority before Tokio's Child drop can reap. Taking
        // the lock also waits for any already-claimed fallback signal to finish.
        if let Some(published) = &self.published {
            published.claim();
        }
        // Cancellation may occur before stop, or while its grace future waits.
        // Preserve cleanup without ever signalling after the final reap.
        if self.observed_exit().is_ok() {
            signal_process_group(self.process_group, SIGKILL);
        }
        // Tokio retains its original kill_on_drop and asynchronous orphan reap.
    }
}

/// One header line of a message frame, as far as this guard judges it.
enum HeaderLine {
    /// Ends the header block: the body of the declared length follows.
    Blank,
    /// Declares the body length of the frame being read.
    Length(usize),
    /// Nothing this guard has an opinion about.
    Other,
}

/// Reader that refuses the two frame headers no language server writes by
/// accident, before the framing layer downstream acts on them.
///
/// `async-lsp` allocates a declared `Content-Length` in full before reading a
/// single body byte, and accumulates a header line until a newline arrives.
/// Both are unbounded, and a failed allocation aborts this process rather
/// than unwinding, so every unsaved buffer in every card goes with it. A
/// server's stdout is the output of an arbitrary configured executable, so
/// the bound belongs on it, exactly as one already bounds its stderr.
///
/// Nothing else is judged here. The parser downstream is strict about
/// `<name>: <value>\r\n`, and ordinary garbage is left to fail there, where
/// the reported reason is the accurate one. A `Content-Length` header is the
/// one exception: whatever this guard cannot accept as a length it refuses,
/// because a length it merely passes on is a length nothing bounds.
pub(super) struct GuardedFrames<R> {
    inner: R,
    /// The header line being read, without its terminator.
    header: Vec<u8>,
    /// Length the current header block has declared, if any.
    declared: Option<usize>,
    /// Body bytes still to be passed through unexamined.
    body: usize,
}

impl<R> GuardedFrames<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            header: Vec::new(),
            declared: None,
            body: 0,
        }
    }

    /// Tracks the framing of bytes about to be handed downstream.
    pub(super) fn inspect(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut rest = bytes;
        while !rest.is_empty() {
            if self.body > 0 {
                let step = self.body.min(rest.len());
                self.body -= step;
                rest = &rest[step..];
                continue;
            }
            let Some(index) = rest.iter().position(|byte| *byte == b'\n') else {
                self.extend(rest)?;
                break;
            };
            self.extend(&rest[..index])?;
            match Self::classify(&self.header)? {
                HeaderLine::Blank => self.body = self.declared.take().unwrap_or(0),
                HeaderLine::Length(length) => self.declared = Some(length),
                HeaderLine::Other => {}
            }
            self.header.clear();
            rest = &rest[index + 1..];
        }
        Ok(())
    }

    pub(super) fn extend(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.header.len() + bytes.len() > MAX_HEADER_LINE_BYTES {
            return Err(io::Error::other(format!(
                "the language server wrote a header line of more than \
                 {MAX_HEADER_LINE_BYTES} bytes without ending it"
            )));
        }
        self.header.extend_from_slice(bytes);
        Ok(())
    }

    /// Reads one complete header line, in the one shape the framing layer
    /// accepts.
    ///
    /// The value of a `Content-Length` header is judged by the very call the
    /// framing layer makes on it — `usize::from_str` — and never by a
    /// character predicate of this guard's own. That is what keeps the two
    /// from drifting apart: every value `async_lsp` will honour is a value
    /// this returns as [`HeaderLine::Length`] and therefore caps, including
    /// the `+60` that `usize::from_str` accepts and a digit test does not,
    /// and every value it will refuse is refused here too.
    fn classify(line: &[u8]) -> io::Result<HeaderLine> {
        let Some(line) = std::str::from_utf8(line)
            .ok()
            .and_then(|line| line.strip_suffix('\r'))
        else {
            return Ok(HeaderLine::Other);
        };
        if line.is_empty() {
            return Ok(HeaderLine::Blank);
        }
        let Some((name, value)) = line.split_once(": ") else {
            return Ok(HeaderLine::Other);
        };
        if !name.eq_ignore_ascii_case("Content-Length") {
            return Ok(HeaderLine::Other);
        }
        match value.parse::<usize>() {
            Ok(length) if length <= MAX_CONTENT_LENGTH => Ok(HeaderLine::Length(length)),
            Ok(length) => Err(io::Error::other(format!(
                "the language server declared a {length}-byte message, \
                 over the {MAX_CONTENT_LENGTH}-byte limit"
            ))),
            // A digit string too large for `usize` lands here too: it is out
            // of range by definition.
            Err(_) => Err(io::Error::other(format!(
                "the language server declared {value:?} as a message length, \
                 which is not one"
            ))),
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for GuardedFrames<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let already = buf.filled().len();
        let guard = self.get_mut();
        match std::pin::Pin::new(&mut guard.inner).poll_read(context, buf) {
            Poll::Ready(Ok(())) => {}
            other => return other,
        }
        // Judged before the caller can act on it: an error here discards the
        // bytes it was about to read, which is the point.
        guard.inspect(&buf.filled()[already..])?;
        Poll::Ready(Ok(()))
    }
}

/// Everything a session needs to speak to one server instance.
pub(super) struct Transport {
    pub(super) reader: Box<dyn AsyncRead + Send + Unpin>,
    pub(super) writer: Box<dyn AsyncWrite + Send + Unpin>,
    pub(super) stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub(super) child: Option<ChildProcess>,
}

/// What to launch, resolved before the session task starts.
#[derive(Debug, Clone)]
pub(super) struct LaunchSpec {
    pub(super) initialization_options: Option<serde_json::Value>,
    pub(super) command: Vec<String>,
    pub(super) root: PathBuf,
}

/// A server being opened. Dropping it abandons the attempt.
pub(super) type Opening =
    std::pin::Pin<Box<dyn Future<Output = Result<Transport, LaunchError>> + Send>>;

pub(super) type TransportFactory = Arc<dyn Fn(LaunchSpec) -> Opening + Send + Sync>;

pub(super) fn transport_factory<F, O>(open: F) -> TransportFactory
where
    F: Fn(LaunchSpec) -> O + Send + Sync + 'static,
    O: Future<Output = Result<Transport, LaunchError>> + Send + 'static,
{
    Arc::new(move |spec| Box::pin(open(spec)))
}

/// Why a server's process could not be launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LaunchError {
    /// The command's first word names no executable on `PATH`: the one cause
    /// the user fixes by installing something rather than by restarting.
    Missing {
        program: String,
    },
    Other(String),
}

impl From<String> for LaunchError {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

impl From<&str> for LaunchError {
    fn from(reason: &str) -> Self {
        Self::Other(reason.to_owned())
    }
}

/// Keep the original directory inode allocated while a server owns its root.
/// A path can be renamed and replaced between watchdog polls; existence alone
/// would then keep a server for the previous checkout alive indefinitely.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct RootIdentity {
    device: u64,
    inode: u64,
}

impl RootIdentity {
    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

pub(super) async fn pin_session_root(root: &Path) -> io::Result<(tokio::fs::File, RootIdentity)> {
    // Linux can pin identity without directory read permissions. Other Unix
    // systems retain a read-only directory descriptor. Both paths run off the
    // application update thread and keep the inode alive through teardown.
    let flags = libc::O_DIRECTORY | libc::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    let flags = flags | libc::O_PATH;
    let directory = tokio::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(root)
        .await?;
    let identity = RootIdentity::from_metadata(&directory.metadata().await?);
    Ok((directory, identity))
}

/// Anchors `path` to `working_directory` without consulting the filesystem.
pub(super) fn absolute_in(working_directory: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        working_directory.join(path)
    }
}

/// Whether the file `path` names carries an execute bit for anyone.
#[cfg(unix)]
fn has_execute_permission(metadata: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0
}

#[cfg(not(unix))]
fn has_execute_permission(_metadata: &std::fs::Metadata) -> bool {
    true
}

/// Whether `path` names something this process could execute.
pub(super) fn is_executable_file(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && has_execute_permission(&metadata),
        Err(_) => false,
    }
}

/// Resolves a configured language-server program to an absolute path, using
/// this process's `PATH` and working directory.
///
/// See [`resolve_program_in`] for why resolution cannot be left to the child.
pub(super) fn resolve_program(program: &str) -> Result<PathBuf, LaunchError> {
    let working_directory = std::env::current_dir()
        .map_err(|error| format!("the working directory could not be read: {error}"))?;
    resolve_program_in(
        program,
        std::env::var_os("PATH").as_deref(),
        &working_directory,
    )
}

/// Resolves `program` against `search_path`, anchoring every relative result
/// to `working_directory`.
///
/// The child is launched with its working directory inside a repository, and
/// on Unix the `chdir` happens before the `execvp` `PATH` search — so leaving
/// a bare program name to the child would resolve every relative `PATH` entry,
/// including the empty entry POSIX defines as "the current directory", against
/// repository content. Resolving in the parent keeps the search anchored to
/// the directory the application itself runs in, and the absolute result the
/// child receives cannot be reinterpreted by its own chdir.
pub(super) fn resolve_program_in(
    program: &str,
    search_path: Option<&OsStr>,
    working_directory: &Path,
) -> Result<PathBuf, LaunchError> {
    let named = Path::new(program);
    // A command naming a path is honoured as written, only anchored: the
    // configuration named a file rather than a program to search for.
    if named
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return Ok(absolute_in(working_directory, named));
    }
    for entry in std::env::split_paths(search_path.unwrap_or_else(|| OsStr::new(""))) {
        let candidate = absolute_in(working_directory, &entry.join(program));
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    Err(LaunchError::Missing {
        program: program.to_owned(),
    })
}

/// Opens the configured server on this computer. Every start passes here
/// before anything runs, and an error is shown as the reason there is none.
pub(super) fn open_process_transport(spec: LaunchSpec) -> Opening {
    Box::pin(async move { spawn_process_transport(&spec) })
}

/// Spawns the configured executable directly: never a shell, always its own
/// process group so a misbehaving server tree can be terminated wholesale.
pub(super) fn spawn_process_transport(spec: &LaunchSpec) -> Result<Transport, LaunchError> {
    let (program, arguments) = spec
        .command
        .split_first()
        .ok_or_else(|| "the language server command is empty".to_owned())?;
    // Resolved in this process, before the child chdirs into the worktree.
    let resolved = resolve_program(program)?;
    let mut command = tokio::process::Command::new(&resolved);
    command
        .args(arguments)
        .current_dir(&spec.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let child = command.spawn().map_err(|error| {
        // The search above found the program, so only a configured path
        // that names nothing, or a script whose interpreter is absent (such
        // as `#!/usr/bin/env node`), is not found now. Neither is the server
        // missing from PATH.
        LaunchError::Other(if error.kind() != io::ErrorKind::NotFound {
            format!("`{program}` could not be started: {error}")
        } else if resolved.exists() {
            format!("`{program}` could not be started: its interpreter was not found")
        } else {
            format!("`{program}` doesn't exist")
        })
    })?;
    let mut child = ChildProcess::new(child)
        .map_err(|error| format!("`{program}` process identity could not be retained: {error}"))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| format!("`{program}` has no stdout pipe"))?;
    let stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| format!("`{program}` has no stdin pipe"))?;
    let stderr = child
        .child
        .stderr
        .take()
        .ok_or_else(|| format!("`{program}` has no stderr pipe"))?;
    Ok(Transport {
        reader: Box::new(stdout),
        writer: Box::new(stdin),
        stderr: Some(Box::new(stderr)),
        child: Some(child),
    })
}
