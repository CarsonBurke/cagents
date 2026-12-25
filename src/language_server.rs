//! A language server for a window on another computer: the far end of
//! `cagents daemon language-server`, which that computer starts over SSH.
//!
//! The helper says [`Reply::Listening`] at once, which tells the window that
//! the link works before anything slow. The window writes one [`Request`] as a
//! line of JSON and gets one more [`Reply`]. Each reply is a line of JSON after
//! [`MARKER`], so that whatever a login file printed first can be skipped. After [`Reply::Ready`] the helper's
//! stdout is the server's, byte for byte, and its stdin carries the server's
//! input in chunks: a big-endian `u32` length, then that many bytes. A chunk
//! of no bytes is a heartbeat. sshd may not notice a link that was silently
//! lost, so a helper that hears nothing for a while takes the window for gone.
//!
//! The server never outlives the helper's reasons to run it: it ends, with
//! everything it left in its process group, when the window's input ends or
//! goes silent, when nobody reads its output any more, or when its folder is
//! replaced. The helper's exit code tells these apart: see
//! [`ROOT_GONE_EXIT`] and [`WINDOW_SILENT_EXIT`].

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Component, Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError, atomic::AtomicBool},
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use serde::{Deserialize, Serialize};

use crate::descriptor::OutputHangup;

/// What a line holding a [`Reply`] starts with.
pub const MARKER: &str = "cagents-language-server ";
/// The most bytes one chunk of the server's input may hold.
pub const MAX_CHUNK: usize = 64 * 1024;
/// The helper's exit code once the server's folder was removed or replaced.
pub const ROOT_GONE_EXIT: u8 = 66;
/// The helper's exit code once the window sent neither input nor a heartbeat
/// for too long.
pub const WINDOW_SILENT_EXIT: u8 = 68;
/// What ssh itself exits with when the connection fails.
const SSH_FAILED_EXIT: u8 = 255;
const MAX_REQUEST: usize = 64 * 1024;
const MAX_MARKERS: usize = 64;
const MAX_MARKER_BYTES: usize = 256;
/// Chunks held for a server that is slow to read its input.
const QUEUED_CHUNKS: usize = 16;

/// What the window asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    /// Which directory a server for the file at `path`, relative to
    /// `worktree`, runs in; see [`crate::language_server_root::discover`].
    FindRoot {
        worktree: PathBuf,
        path: PathBuf,
        markers: Vec<String>,
    },
    /// Run `command` in `root`.
    Start { command: Vec<String>, root: PathBuf },
}

/// What the helper says: `Listening`, then the answer to the [`Request`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// The helper is here, and has done nothing yet.
    Listening,
    /// Both canonical on this computer.
    Root { worktree: PathBuf, root: PathBuf },
    /// The server runs; its output follows.
    Ready,
    /// No such program is installed here.
    Missing { program: String },
    /// The request can't be carried out, for a reason to show the person.
    Refused { reason: String },
}

/// How long each part of serving may take.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// For the request to arrive.
    request: Duration,
    /// Between two chunks, before the window counts as gone.
    silence: Duration,
    /// Between looks at the folder and at the silence.
    check: Duration,
    /// For a server that was told to end by its input ending, and for the
    /// last output of one that ended.
    grace: Duration,
    /// Between `SIGTERM` and `SIGKILL`.
    termination: Duration,
}

const LIMITS: Limits = Limits {
    request: Duration::from_secs(10),
    silence: Duration::from_secs(60),
    check: Duration::from_secs(5),
    grace: Duration::from_millis(500),
    termination: Duration::from_secs(1),
};

/// Writes `bytes` as the server's input, in as many chunks as they need.
pub fn write_chunks(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    for chunk in bytes.chunks(MAX_CHUNK) {
        // At most MAX_CHUNK, which fits.
        output.write_all(&(chunk.len() as u32).to_be_bytes())?;
        output.write_all(chunk)?;
    }
    Ok(())
}

/// Says the window is still there.
pub fn write_heartbeat(output: &mut impl Write) -> io::Result<()> {
    output.write_all(&0_u32.to_be_bytes())
}

/// The next chunk, empty for a heartbeat, or `None` where the input ends
/// between two.
fn read_chunk(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut length = [0; 4];
    let mut filled = 0;
    while filled < length.len() {
        match input.read(&mut length[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a chunk of {length} bytes is over the limit of {MAX_CHUNK}"),
        ));
    }
    let mut chunk = vec![0; length];
    input.read_exact(&mut chunk)?;
    Ok(Some(chunk))
}

/// Finds `program` on `search_path`, as an absolute path. Every relative
/// result is anchored to `working_directory`. `None` when no entry has it.
///
/// A server is launched with its working directory inside a repository, and
/// on Unix the `chdir` happens before the `execvp` `PATH` search, so leaving
/// a bare program name to the child would resolve every relative `PATH` entry,
/// including the empty entry POSIX defines as "the current directory", against
/// repository content. Resolving before the launch keeps the search anchored
/// to `working_directory`, and the absolute result the child receives cannot
/// be reinterpreted by its own chdir.
pub fn resolve_program(
    program: &str,
    search_path: Option<&OsStr>,
    working_directory: &Path,
) -> Option<PathBuf> {
    let named = Path::new(program);
    // A command naming a path is honoured as written, only anchored: the
    // configuration named a file rather than a program to search for.
    if named
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return Some(working_directory.join(named));
    }
    std::env::split_paths(search_path?)
        .map(|entry| working_directory.join(entry).join(program))
        .find(|candidate| is_executable_file(candidate))
}

/// Whether `path` names a file that carries an execute bit for anyone.
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Answers the one request on stdin, and runs the server it asks for until
/// the server or the window is done. Returns the code to exit with.
pub fn serve() -> io::Result<u8> {
    // Whatever asks chooses the command, so only the person may.
    if std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "A language server for another computer requires your own terminal",
        ));
    }
    if crate::device::is_remote() {
        return Err(io::Error::other(
            "a language server cannot be started for another device",
        ));
    }
    // Unbuffered handles of our own: threads that may still be blocked on
    // them when the server ends must not hold the standard library's locks.
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    serve_on(input, output, crate::account::login_path::resolved, LIMITS)
}

fn serve_on(
    input: File,
    mut output: File,
    search_path: impl FnOnce() -> Option<OsString>,
    limits: Limits,
) -> io::Result<u8> {
    reply(&mut output, &Reply::Listening)?;
    let mut input = BufReader::with_capacity(MAX_CHUNK, input);
    let answer = match read_request(&mut input, Instant::now() + limits.request) {
        Ok(Request::FindRoot {
            worktree,
            path,
            markers,
        }) => find_root(&worktree, &path, &markers),
        Ok(Request::Start { command, root }) => {
            // Before the folder is opened: a login shell can take seconds, in
            // which the window may leave and the worktree be deleted.
            let search_path = search_path();
            if window_left(&mut input)? {
                return Ok(0);
            }
            match start(&command, &root, search_path) {
                Ok((server, folder)) => return supervise(server, folder, input, output, limits),
                Err(answer) => answer,
            }
        }
        Err(error) => refused(error),
    };
    reply(&mut output, &answer)?;
    Ok(0)
}

fn refused(reason: impl ToString) -> Reply {
    Reply::Refused {
        reason: reason.to_string(),
    }
}

fn reply(output: &mut impl Write, answer: &Reply) -> io::Result<()> {
    let mut line = MARKER.as_bytes().to_vec();
    serde_json::to_writer(&mut line, answer)?;
    line.push(b'\n');
    output.write_all(&line)
}

/// Reads the request's line. What the window sent after it stays in `input`.
fn read_request(input: &mut BufReader<File>, deadline: Instant) -> io::Result<Request> {
    let mut line = Vec::new();
    loop {
        if input.buffer().is_empty()
            && !crate::descriptor::wait_for_activity(
                input.get_ref().as_fd(),
                libc::POLLIN,
                Some(deadline),
            )?
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "The request did not arrive in time",
            ));
        }
        let available = match input.fill_buf() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            available => available?,
        };
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "The connection ended before the request did",
            ));
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        line.extend_from_slice(&available[..end.unwrap_or(available.len())]);
        let used = end.map_or(available.len(), |end| end + 1);
        input.consume(used);
        if line.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The request is too long",
            ));
        }
        if end.is_some() {
            break;
        }
    }
    serde_json::from_slice(&line).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("The request isn't one this version of cagents knows: {error}"),
        )
    })
}

/// Whether the window's input ended, without waiting for more of it.
fn window_left(input: &mut BufReader<File>) -> io::Result<bool> {
    if !input.buffer().is_empty()
        || !crate::descriptor::wait_for_activity(
            input.get_ref().as_fd(),
            libc::POLLIN,
            Some(Instant::now() + Duration::from_millis(1)),
        )?
    {
        return Ok(false);
    }
    // A socket whose other end closed can answer with an error instead.
    Ok(matches!(input.fill_buf(), Ok([]) | Err(_)))
}

fn find_root(worktree: &Path, path: &Path, markers: &[String]) -> Reply {
    if !worktree.is_absolute() {
        return refused("The worktree must be an absolute path");
    }
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return refused("The file must be inside the worktree");
    }
    if markers.len() > MAX_MARKERS || markers.iter().any(|marker| marker.len() > MAX_MARKER_BYTES) {
        return refused("The language server has too many project markers, or too long ones");
    }
    let worktree = match worktree.canonicalize() {
        Ok(worktree) => worktree,
        Err(error) => {
            return refused(format!(
                "{} could not be opened: {error}",
                worktree.display()
            ));
        }
    };
    let root = crate::language_server_root::discover(
        &worktree.join(path),
        &worktree,
        markers,
        &AtomicBool::new(false),
    )
    .unwrap_or_else(|| worktree.clone());
    // The reply is JSON, and the root is the worktree or inside it.
    if root.to_str().is_none() {
        return refused(format!(
            "{} has a name that isn't valid UTF-8",
            root.display()
        ));
    }
    Reply::Root { worktree, root }
}

/// The directory `metadata` describes, whatever its name is by now.
fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// A running server, whose process group ends with this value.
struct Server {
    child: Child,
    /// Set once the child is reaped, after which its group's id may be
    /// another's.
    status: Option<ExitStatus>,
}

/// The folder a server runs in.
struct Folder {
    root: PathBuf,
    /// Keeps the folder's inode from being used again while it is compared.
    directory: File,
}

/// Starts `command` in `root`, or says why it can't.
fn start(
    command: &[String],
    root: &Path,
    search_path: Option<OsString>,
) -> Result<(Server, Folder), Reply> {
    let Some((program, arguments)) = command
        .split_first()
        .filter(|(program, _)| !program.is_empty())
    else {
        return Err(refused("The language server command is empty"));
    };
    if !root.is_absolute() {
        return Err(refused("The project folder must be an absolute path"));
    }
    // Linux can hold a directory it has no permission to read.
    let flags = libc::O_DIRECTORY | libc::O_CLOEXEC;
    #[cfg(target_os = "linux")]
    let flags = flags | libc::O_PATH;
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(root)
        .map_err(|error| refused(format!("{} could not be opened: {error}", root.display())))?;
    // Never the project, whose files must not stand in for the person's
    // programs.
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/"));
    let resolved =
        resolve_program(program, search_path.as_deref(), &home).ok_or_else(|| Reply::Missing {
            program: program.clone(),
        })?;
    let mut process = Command::new(&resolved);
    process
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0);
    match search_path {
        Some(path) => process.env("PATH", path),
        None => process.env_remove("PATH"),
    };
    crate::install_guard::sanitize_child_environment(&mut process);
    let folder = directory.as_raw_fd();
    // SAFETY: the hook only makes async-signal-safe system calls and
    // allocates nothing, and `directory` stays open past the spawn.
    unsafe {
        process.pre_exec(move || {
            // The folder that was opened, not whatever has its name now.
            if libc::fchdir(folder) != 0 {
                return Err(io::Error::last_os_error());
            }
            crate::daemon::seal_inherited_descriptors()
        });
    }
    let child = process.spawn().map_err(|error| {
        // The search found the program, so only a configured path that
        // names nothing, or a script whose interpreter is absent (such as
        // `#!/usr/bin/env node`), is not found now.
        refused(if error.kind() != io::ErrorKind::NotFound {
            format!("`{program}` could not be started: {error}")
        } else if resolved.exists() {
            format!("`{program}` could not be started: its interpreter was not found")
        } else {
            format!("`{program}` doesn't exist")
        })
    })?;
    Ok((
        Server {
            child,
            status: None,
        },
        Folder {
            root: root.to_owned(),
            directory,
        },
    ))
}

impl Folder {
    /// Whether another folder, or none, has the name of the server's by now.
    fn replaced(&self) -> bool {
        let Ok(own) = self.directory.metadata() else {
            return false;
        };
        match fs::metadata(&self.root) {
            Ok(current) => identity(&current) != identity(&own),
            // Any other failure says nothing about what is there.
            Err(error) => matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ),
        }
    }
}

impl Server {
    /// Kills whatever is left of the group, and reaps the server. Until then
    /// the unreaped server keeps the group's id from being given to another.
    fn reap(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        crate::process::signal_process_group(self.child.id(), libc::SIGKILL);
        let status = self.child.wait()?;
        self.status = Some(status);
        Ok(status)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.reap();
    }
}

/// Since when the helper has waited for the window's next chunk: `None` while
/// it hands one to the server, since a server that is slow to read says
/// nothing about the window.
#[derive(Clone)]
struct Waiting(Arc<Mutex<Option<Instant>>>);

impl Waiting {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Some(Instant::now()))))
    }

    fn set(&self, since: Option<Instant>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = since;
    }

    fn longer_than(&self, limit: Duration) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|since| since.elapsed() > limit)
    }
}

/// A part of the session that is over. Each is reported once.
#[derive(Debug, Clone, Copy)]
enum Event {
    /// The window sends no more input, or the server takes no more.
    Input,
    /// The server writes no more output, or nobody reads it.
    Output,
    /// The server exited, and is not reaped yet.
    Exit,
}

/// What is over so far.
struct Progress {
    events: Receiver<Event>,
    output: bool,
    exit: bool,
}

impl Progress {
    /// Waits for the next event. False once `deadline` passes without one.
    fn next(&mut self, deadline: Instant) -> bool {
        match self.events.recv_deadline(deadline) {
            Ok(Event::Input) => true,
            Ok(Event::Output) => {
                self.output = true;
                true
            }
            Ok(Event::Exit) => {
                self.exit = true;
                true
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => false,
        }
    }

    /// Whether the server exits within `limit`.
    fn exits_within(&mut self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while !self.exit && self.next(deadline) {}
        self.exit
    }

    /// Lets the output that is still on its way arrive, for up to `limit`: a
    /// process the server left behind may hold the pipe open for good.
    fn drain(&mut self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !self.output && self.next(deadline) {}
    }
}

fn supervise(
    mut server: Server,
    folder: Folder,
    input: BufReader<File>,
    mut output: File,
    limits: Limits,
) -> io::Result<u8> {
    // Dropping the server on any error here ends it.
    reply(&mut output, &Reply::Ready)?;
    let missing_pipe = || io::Error::other("the language server has no pipe");
    let stdin = server.child.stdin.take().ok_or_else(missing_pipe)?;
    let stdout = server.child.stdout.take().ok_or_else(missing_pipe)?;
    let pid = server.child.id();
    let waiting = Waiting::new();
    // Room for every event there is, so no thread waits to report one.
    let (events, received) = crossbeam_channel::bounded(3);
    let (chunks, queued) = crossbeam_channel::bounded(QUEUED_CHUNKS);
    // None of these is joined: each may be blocked on a peer that is gone,
    // and ends with this process.
    let spawn = |name: &str, event: Event, work: Box<dyn FnOnce() + Send>| {
        let events = events.clone();
        thread::Builder::new().name(name.into()).spawn(move || {
            work();
            let _ = events.send(event);
        })
    };
    spawn(
        "cagents-lsp-exit",
        Event::Exit,
        Box::new(move || wait_for_exit(pid)),
    )?;
    spawn(
        "cagents-lsp-output",
        Event::Output,
        Box::new(move || copy_output(stdout, output)),
    )?;
    let input_waiting = waiting.clone();
    spawn(
        "cagents-lsp-input",
        Event::Input,
        Box::new(move || {
            if let Err(error) = read_input(input, &chunks, &input_waiting) {
                report(&error.to_string());
            }
        }),
    )?;
    thread::Builder::new()
        .name("cagents-lsp-stdin".into())
        .spawn(move || write_input(stdin, &queued))?;

    let mut progress = Progress {
        events: received,
        output: false,
        exit: false,
    };
    let mut silent = false;
    while !progress.next(Instant::now() + limits.check) {
        silent = waiting.longer_than(limits.silence);
        if silent || folder.replaced() {
            break;
        }
    }
    let reason = if silent {
        report("the window stopped answering");
        Some(WINDOW_SILENT_EXIT)
    } else if folder.replaced() {
        // Also when the server ended first: this is likely why.
        report("the project folder was removed or replaced");
        Some(ROOT_GONE_EXIT)
    } else {
        None
    };
    // An open folder would keep its worktree from being deleted.
    drop(folder);

    // A server whose input or output ended is usually already on its way out.
    let exited = progress.exits_within(limits.grace);
    if exited {
        progress.drain(limits.grace);
    } else {
        crate::process::signal_process_group(pid, libc::SIGTERM);
        progress.exits_within(limits.termination);
    }
    let status = server.reap()?;
    Ok(match reason {
        Some(code) => code,
        None if exited => server_exit(status.code()),
        None => 0,
    })
}

/// The helper's exit code for a server that ended by itself with `code`, or by
/// a signal: its own, unless that one means something else here.
fn server_exit(code: Option<i32>) -> u8 {
    code.and_then(|code| u8::try_from(code).ok())
        .filter(|code| ![ROOT_GONE_EXIT, WINDOW_SILENT_EXIT, SSH_FAILED_EXIT].contains(code))
        .unwrap_or(1)
}

/// Says why serving ended, to whoever still reads this helper's stderr.
fn report(message: &str) {
    let _ = writeln!(io::stderr(), "cagents daemon language-server: {message}");
}

/// Returns once the child `pid` has exited, leaving it to be reaped.
fn wait_for_exit(pid: u32) {
    loop {
        // SAFETY: siginfo_t is plain data for which zeroes are valid.
        let mut information: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `information` is writable for the call.
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut information,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Copies the server's output until it ends or nobody reads it any more, which
/// is noticed without the server having to write.
fn copy_output(mut stdout: ChildStdout, mut output: File) {
    let Ok(hangup) = OutputHangup::new(output.as_fd()) else {
        return;
    };
    // Either end failing ends the session; there is nobody left to tell.
    let _ = crate::device::copy_until_hangup(&mut stdout, &mut output, &hangup);
}

/// Queues the window's chunks for the server until either is done.
fn read_input(
    mut input: BufReader<File>,
    chunks: &Sender<Vec<u8>>,
    waiting: &Waiting,
) -> io::Result<()> {
    loop {
        waiting.set(Some(Instant::now()));
        let Some(chunk) = read_chunk(&mut input)? else {
            return Ok(());
        };
        waiting.set(None);
        if !chunk.is_empty() && chunks.send(chunk).is_err() {
            return Ok(());
        }
    }
}

/// Writes what is queued to the server, then closes its input.
fn write_input(mut stdin: ChildStdin, queued: &Receiver<Vec<u8>>) {
    for chunk in queued {
        if stdin.write_all(&chunk).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
