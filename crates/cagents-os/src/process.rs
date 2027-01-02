//! Bounded synchronous process execution shared by UI services and daemon workers.

pub mod clock;
#[cfg(any(target_os = "macos", test))]
pub mod ending;
pub mod identity;
mod image;
#[cfg(target_os = "macos")]
pub mod inspect;
mod output;
/// The line that stands for what a command run with
/// [`CommandSpec::keep_output_ends`] printed and wasn't kept.
pub use output::DROPPED as OUTPUT_DROPPED;
/// The lines a program printed, made fit for a person to read.
pub use output::readable as readable_lines;
pub use output::without_escapes;
mod poll;
pub mod stat;
#[cfg(target_os = "macos")]
pub mod table;

#[cfg(feature = "host")]
pub use image::command_line;
pub use image::current_executable;
#[cfg(all(target_os = "macos", feature = "host"))]
pub use image::own_code_address;
#[cfg(any(feature = "host", feature = "ui"))]
pub use image::own_image;
#[cfg(any(feature = "host", feature = "ui"))]
pub use image::pin_own_image;
#[cfg(target_os = "macos")]
pub use image::{mapped_executable_identity, mapped_region_identity};

use crate::descriptor::{OutputHangup, set_nonblocking};
#[cfg(all(target_os = "macos", feature = "host"))]
pub use identity::group_members;
use identity::{child_exit_status, child_identity};
#[cfg(all(test, target_os = "linux"))]
use std::os::fd::FromRawFd;

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt,
    io::{self, Read, Write},
    os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
pub use inspect::OpenFile;

/// The executable and command line of process `pid`, its arguments each
/// followed by a NUL, the program first, as Linux's `/proc/<pid>/cmdline`
/// holds them. Darwin reads both through a pin, so neither can describe a
/// successor to the pid.
///
/// # Errors
///
/// Returns the underlying error when either cannot be read, `NotFound` when
/// the process has gone, and on Darwin `InvalidData` when it wrote over its
/// arguments, so that they no longer say how it was started.
#[cfg(feature = "host")]
pub fn program_of(pid: u32) -> io::Result<(PathBuf, Vec<u8>)> {
    #[cfg(target_os = "linux")]
    {
        Ok((
            std::fs::read_link(format!("/proc/{pid}/exe"))?,
            std::fs::read(format!("/proc/{pid}/cmdline"))?,
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let process = crate::pinned_process::PinnedProcess::open(pid)?;
        let read = process.arguments()?;
        if read.rewritten {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the process wrote over its arguments",
            ));
        }
        Ok((process.executable()?, read.command_line()))
    }
}

/// Independent observations of one pinned process in an account census.
#[cfg(all(target_os = "macos", feature = "host"))]
pub struct AccountProgram {
    pub pid: libc::pid_t,
    /// The kernel's start time for the process, which with `pid` names it.
    pub start: u64,
    pub executable: io::Result<PathBuf>,
    pub arguments: Vec<u8>,
    /// Whether the process wrote over its arguments, so that `arguments` can
    /// exclude nothing.
    pub rewritten: bool,
}

/// Observe a census candidate, reading arguments if the executable could
/// match or its path is unreadable. Both reads refer to the same pinned PID.
/// A candidate that can't be read because it is exiting is waited for while
/// there is `patience`, and is none once it has ended.
///
/// # Errors
///
/// Returns the underlying error if the candidate might still run and cannot
/// be pinned or its needed arguments cannot be read, and `TimedOut` if it was
/// still exiting when `patience` ran out.
#[cfg(all(target_os = "macos", feature = "host"))]
pub fn inspect_account_program(
    pid: u32,
    uid: u32,
    patience: &ending::Patience,
    candidate_image: impl FnOnce(&Path) -> bool,
) -> io::Result<Option<AccountProgram>> {
    use crate::pinned_process::PinnedProcess;
    use ending::Stage;

    let number = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
    // `None` if the process that could not be read has ended. A pid names
    // nothing else until its process is reaped, so an end seen here is that
    // process's, or that of one which took its pid after it.
    let unread = |error| match table::stage(number, patience) {
        Ok(Stage::Ended) => Ok(None),
        Ok(Stage::Exiting) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "it is still exiting",
        )),
        Ok(Stage::Running) | Err(_) => Err(error),
    };
    let pinned = match PinnedProcess::open(pid) {
        Ok(pinned) => pinned,
        Err(error) => {
            // A failed start-time read or pin cannot exclude a live writer.
            // The short BSD record can still settle an ended process or a PID
            // that no longer belongs to this account, without its image.
            if table::short_bsd_info(number).is_ok_and(|row| row.pbsi_uid != uid) {
                return Ok(None);
            }
            return unread(error);
        }
    };
    let executable = pinned.executable();
    if executable
        .as_deref()
        .is_ok_and(|path| !candidate_image(path))
    {
        return Ok(None);
    }
    let arguments = pinned.arguments();
    if pinned.exited()? {
        return Ok(None);
    }
    let arguments = match arguments {
        Ok(arguments) => arguments,
        Err(error) => {
            let ended = unread(error);
            // The pin remembers the end even if another process now runs
            // under the pid.
            return if pinned.exited()? { Ok(None) } else { ended };
        }
    };
    Ok(Some(AccountProgram {
        pid: number,
        start: pinned.started_ticks(),
        executable,
        arguments: arguments.command_line(),
        rewritten: arguments.rewritten,
    }))
}

/// The first process of this account, other than this one, that holds open
/// a file `wanted` accepts.
///
/// A process that exits during the census, or whose descriptors the kernel
/// refuses this account, as it refuses a protected process's, is passed
/// over: it names nothing, as on Linux a process whose `/proc/<pid>/fd` does
/// not read names nothing.
///
/// # Errors
///
/// Returns the underlying error when the process table, or a listed
/// process's descriptors, cannot be read for any other reason.
#[cfg(all(target_os = "macos", feature = "host"))]
pub fn account_process_holding(
    mut wanted: impl FnMut(&OpenFile) -> bool,
) -> io::Result<Option<u32>> {
    let own = std::process::id();
    for pid in table::list(crate::user_runtime::current_uid())? {
        // launchd is not this account's, and cannot be pinned.
        if pid == own || pid <= 1 {
            continue;
        }
        let files = match crate::pinned_process::PinnedProcess::open(pid)
            .and_then(|process| process.open_files())
        {
            Ok(files) => files,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if files.iter().any(&mut wanted) {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Names this process for `ps` and `top`. Darwin names a process after its
/// executable image and offers no way to rename it, so there this does nothing.
#[cfg(feature = "host")]
pub fn set_name(name: &std::ffi::CStr) {
    #[cfg(target_os = "linux")]
    // SAFETY: the name is NUL-terminated and outlives the call.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, name.as_ptr());
    }
    #[cfg(target_os = "macos")]
    let _ = name;
}

/// Makes this process the parent of every orphan among its descendants, so it
/// can reap them and prove none is left. Darwin hands orphans to launchd and
/// has no subreaper, so it refuses rather than let a holder claim a proof it
/// cannot make; the descendant tracker replaces this there (#4045).
#[cfg(feature = "host")]
pub fn become_subreaper() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl takes scalar arguments.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "macOS has no subreaper to own a provider's orphans",
    ))
}

/// How long a terminated process group is given to exit on SIGTERM before it
/// is killed outright.
///
/// This and the two signal numbers below are crate-internal rather than
/// public: `cagents::lsp` terminates language-server process groups through the
/// same primitives so that the crate keeps exactly one implementation of
/// process-group signalling, and therefore exactly one `unsafe` block.
pub const TERMINATION_GRACE: Duration = Duration::from_millis(150);
pub const SIGTERM: i32 = 15;
pub const SIGKILL: i32 = 9;
/// How long the executor waits, after a child has been terminated, for the
/// pipes to drain and for the kernel to report the exit status, before it
/// stops draining its pipes and returns without one.
///
/// A bound is required rather than merely nice: a hook can `setsid` a
/// background process that escapes the killed process group while still
/// holding the child's stdout or stderr, and the caller of a mutation holds
/// that repository's mutation lock for the whole call.
pub const CLEANUP_GRACE: Duration = Duration::from_millis(500);
/// How long a command that has exited waits for output from a process it left
/// behind, when only the ends of that output are kept.
const LINGERING_OUTPUT: Duration = Duration::from_secs(2);
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_STDOUT_LIMIT: usize = 16 * 1024 * 1024;
pub const DEFAULT_STDERR_LIMIT: usize = 4 * 1024 * 1024;
const FAILURE_EXCERPT_LIMIT: usize = 64 * 1024;

/// Descriptor numbers are part of an invocation's identity. Keeping the owner
/// in both the spec and the prepared Command prevents reuse before spawn.
#[derive(Debug, Clone)]
struct InheritedFile(Arc<std::fs::File>);

impl PartialEq for InheritedFile {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for InheritedFile {}

fn validate_inherited_fd(fd: i32) -> io::Result<()> {
    if fd < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "inherited descriptors must not name standard input, output, or error",
        ));
    }
    Ok(())
}
/// Input exposed through a FIFO that Git opens after entering its worktree.
#[derive(Clone)]
pub struct CheckoutInput(Arc<CheckoutInputState>);

struct CheckoutInputState {
    fifo: PathBuf,
    working_directory: (u64, u64),
    verify: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
}

impl fmt::Debug for CheckoutInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CheckoutInput").field(&self.0.fifo).finish()
    }
}

impl PartialEq for CheckoutInput {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CheckoutInput {}

impl CheckoutInput {
    pub fn new(
        fifo: PathBuf,
        directory: &crate::fs_safety::Root,
        verify: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = directory.metadata()?;
        Ok(Self(Arc::new(CheckoutInputState {
            fifo,
            working_directory: (metadata.dev(), metadata.ino()),
            verify: Box::new(verify),
        })))
    }

    fn open_writer(&self, pid: u32) -> io::Result<Option<std::fs::File>> {
        use std::os::unix::fs::OpenOptionsExt;
        let writer = match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(&self.0.fifo)
        {
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
            result => result?,
        };
        #[cfg(target_os = "linux")]
        let cwd = {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(format!("/proc/{pid}/cwd"))?;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(target_os = "macos")]
        let cwd = inspect::working_directory_identity(pid)?;
        if cwd != self.0.working_directory {
            return Err(io::Error::other("Git entered a different checkout"));
        }
        (self.0.verify)()?;
        Ok(Some(writer))
    }
}

/// A command invocation. `program` and every argument are passed directly to
/// [`Command`]; this type never accepts a shell command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub current_dir: Option<PathBuf>,
    pub environment: BTreeMap<OsString, OsString>,
    pub removed_environment: Vec<OsString>,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Option<Duration>,
    termination_grace: Duration,
    pub stdout_limit: usize,
    pub stderr_limit: usize,
    keeps_output_ends: bool,
    // Borrowed only during execute; the journal holds a scoped SH lock. The
    // child opens its independent SH description after fork and retains it across exec.
    pub inherited_lease: Option<i32>,
    inherited_files: Vec<InheritedFile>,
    held_directory: Option<InheritedFile>,
    checkout_input: Option<CheckoutInput>,
}

impl CommandSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            arguments: Vec::new(),
            current_dir: None,
            environment: BTreeMap::new(),
            removed_environment: Vec::new(),
            stdin: None,
            timeout: Some(DEFAULT_COMMAND_TIMEOUT),
            termination_grace: TERMINATION_GRACE,
            stdout_limit: DEFAULT_STDOUT_LIMIT,
            stderr_limit: DEFAULT_STDERR_LIMIT,
            keeps_output_ends: false,
            inherited_lease: None,
            inherited_files: Vec::new(),
            held_directory: None,
            checkout_input: None,
        }
    }

    pub fn arg(mut self, argument: impl Into<OsString>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn args<I, S>(mut self, arguments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, path: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(path.into());
        self.held_directory = None;
        self
    }

    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.environment.insert(name.into(), value.into());
        self
    }

    pub fn env_remove(mut self, name: impl Into<OsString>) -> Self {
        self.removed_environment.push(name.into());
        self
    }

    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(bytes.into());
        self
    }

    pub fn checkout_input(mut self, input: CheckoutInput, bytes: Vec<u8>) -> Self {
        self.checkout_input = Some(input);
        self.stdin(bytes)
    }

    fn pipes_stdin(&self) -> bool {
        if self.checkout_input.is_some() {
            return false;
        }
        self.stdin.is_some()
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Lets the command run for as long as it takes. For one a person can
    /// cancel, such as a commit whose hooks run a test suite.
    pub fn without_timeout(mut self) -> Self {
        self.timeout = None;
        self
    }

    /// How long the command may take to clean up once it is told to stop,
    /// before it is killed. For one that takes back what it made, such as a
    /// checkout.
    pub fn termination_grace(mut self, grace: Duration) -> Self {
        self.termination_grace = grace;
        self
    }

    /// Keeps only the start and end of long output, instead of stopping a
    /// command that prints more than its limit. For one whose output is read
    /// by a person and only when it fails, such as a commit's hooks.
    pub fn keep_output_ends(mut self) -> Self {
        self.keeps_output_ends = true;
        self.output_limits(FAILURE_EXCERPT_LIMIT, FAILURE_EXCERPT_LIMIT)
    }

    pub fn output_limits(mut self, stdout_limit: usize, stderr_limit: usize) -> Self {
        self.stdout_limit = stdout_limit;
        self.stderr_limit = stderr_limit;
        self
    }

    /// Retains the exact descriptor number a child names, as
    /// `/proc/self/fd/<number>` on Linux or `/dev/fd/<number>` on Darwin.
    /// The parent keeps CLOEXEC; only a forked child clears it. Ownership is
    /// also retained by `to_command`, even if this spec is dropped first.
    pub fn inherit_file(mut self, file: Arc<std::fs::File>) -> io::Result<Self> {
        validate_inherited_fd(file.as_raw_fd())?;
        self.inherited_files.push(InheritedFile(file));
        Ok(self)
    }

    /// Starts the child in a retained directory even if its pathname moves.
    /// Darwin's /dev/fd duplicates the descriptor but cannot traverse it.
    /// Resolve the executable before changing cwd so relative PATH entries
    /// cannot take a different program from the retained directory.
    pub fn cwd_held(mut self, directory: Arc<std::fs::File>) -> io::Result<Self> {
        if !self.program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a retained working directory requires an absolute executable",
            ));
        }
        validate_inherited_fd(directory.as_raw_fd())?;
        self.current_dir = None;
        self.held_directory = Some(InheritedFile(directory));
        Ok(self)
    }

    pub fn to_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
            if let Some(lease) = self.inherited_lease {
                let reopen = LeaseReopen::prepare(lease);
                // SAFETY: the path and identity are prepared before fork. Only
                // open, fstat, flock and close run here; the child alone creates
                // its independent, non-CLOEXEC shared lease description.
                unsafe {
                    command.pre_exec(move || reopen.shared_in_child());
                }
            }
            if !self.inherited_files.is_empty() {
                // Clone before fork. The closure owns these handles through
                // spawn and never allocates, locks, or drops them in the child.
                let inherited = self.inherited_files.clone();
                // SAFETY: only async-signal-safe fcntl calls run after fork.
                // Each fd has an owning Arc captured by this Command.
                unsafe {
                    command.pre_exec(move || {
                        for file in &inherited {
                            let fd = file.0.as_raw_fd();
                            let flags = libc::fcntl(fd, libc::F_GETFD);
                            if flags == -1
                                || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1
                            {
                                return Err(io::Error::last_os_error());
                            }
                        }
                        Ok(())
                    });
                }
            }
            if let Some(directory) = &self.held_directory {
                let directory = directory.clone();
                // SAFETY: fchdir is async-signal-safe and the captured File
                // keeps the descriptor open until the child execs.
                unsafe {
                    command.pre_exec(move || {
                        if libc::fchdir(directory.0.as_raw_fd()) == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
        }
        command.args(&self.arguments);
        if let Some(current_dir) = &self.current_dir {
            command.current_dir(current_dir);
        }
        for name in &self.removed_environment {
            command.env_remove(name);
        }
        command.envs(&self.environment);
        command.stdin(if self.pipes_stdin() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }
}

/// How a child reopens the journal lease as its own open file description, so
/// its shared lock outlives the parent's. Linux reopens the descriptor through
/// `/proc/self/fd`. Darwin's `/dev/fd` would only duplicate the parent's
/// description, so the child opens the lease's path and proves it reached the
/// same file before locking it.
struct LeaseReopen {
    path: Result<std::ffi::CString, i32>,
    #[cfg(target_os = "macos")]
    identity: (libc::dev_t, libc::ino_t),
}

impl LeaseReopen {
    #[cfg(target_os = "linux")]
    fn prepare(lease: i32) -> Self {
        Self {
            path: Ok(std::ffi::CString::new(format!("/proc/self/fd/{lease}")).unwrap()),
        }
    }

    #[cfg(target_os = "macos")]
    fn prepare(lease: i32) -> Self {
        let failed = |error: io::Error| Self {
            path: Err(error.raw_os_error().unwrap_or(libc::EIO)),
            identity: (0, 0),
        };
        // SAFETY: an all-zero stat is a valid output buffer for fstat.
        let mut status: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(lease, &mut status) } != 0 {
            return failed(io::Error::last_os_error());
        }
        let mut path = vec![0_u8; libc::PATH_MAX as usize];
        // SAFETY: F_GETPATH writes at most PATH_MAX bytes, NUL included.
        if unsafe { libc::fcntl(lease, libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
            return failed(io::Error::last_os_error());
        }
        let length = path
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(path.len());
        path.truncate(length);
        Self {
            path: std::ffi::CString::new(path).map_err(|_| libc::EINVAL),
            identity: (status.st_dev, status.st_ino),
        }
    }

    /// Runs between fork and exec: async-signal-safe calls only, no allocation.
    fn shared_in_child(&self) -> io::Result<()> {
        let path = self
            .path
            .as_ref()
            .map_err(|&errno| io::Error::from_raw_os_error(errno))?;
        // `/proc/self/fd` entries are magic links, so only Darwin's real path
        // refuses a final symlink.
        #[cfg(target_os = "linux")]
        let flags = libc::O_RDWR;
        #[cfg(target_os = "macos")]
        let flags = libc::O_RDWR | libc::O_NOFOLLOW;
        // SAFETY: the path is NUL-terminated and outlives the call.
        let child_lease = unsafe { libc::open(path.as_ptr(), flags) };
        if child_lease == -1 {
            return Err(io::Error::last_os_error());
        }
        let refuse = |error: io::Error| {
            // SAFETY: the descriptor was opened above and is closed once.
            unsafe { libc::close(child_lease) };
            Err(error)
        };
        #[cfg(target_os = "macos")]
        {
            // SAFETY: an all-zero stat is a valid output buffer for fstat.
            let mut status: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(child_lease, &mut status) } != 0 {
                return refuse(io::Error::last_os_error());
            }
            if (status.st_dev, status.st_ino) != self.identity {
                return refuse(io::Error::from_raw_os_error(libc::ESTALE));
            }
        }
        // SAFETY: the descriptor is open and owned by this child.
        if unsafe { libc::flock(child_lease, libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return refuse(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessFailureKind {
    Spawn,
    /// Not started because what would run it refused to, as a device does a
    /// command no review makes, or can't, as an older device can't run a
    /// window's commands at all. Its message is the whole of what to say.
    Refused,
    Io,
    Cancelled,
    TimedOut,
    Exit,
    OutputLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessFailure {
    pub kind: ProcessFailureKind,
    pub program: PathBuf,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub message: String,
    /// False means the executable never started, so it cannot have produced an
    /// external side effect.
    pub started: bool,
}

impl fmt::Display for ProcessFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.kind == ProcessFailureKind::Refused {
            return formatter.write_str(&self.message);
        }
        let reason = self.exit_reason();
        let reason = reason.as_deref().unwrap_or(&self.message);
        write!(formatter, "{}: {reason}", self.program.display())
    }
}

impl std::error::Error for ProcessFailure {}

/// How much of one stderr line a notice is given, in characters.
///
/// A notice is one line in a surface of fixed height, and a process relays
/// whatever the server or the remote hook said, which can run to a paragraph.
pub const FAILURE_DETAIL_LIMIT: usize = 200;

impl ProcessFailure {
    /// What to report about this failure, in whichever words actually describe
    /// it.
    ///
    /// [`ProcessFailureKind::Exit`] is the one kind whose own `message` says
    /// nothing: `process exited with status 4` is a number standing in for
    /// the two sentences `gh` wrote about how to log in, or for `fatal: not a
    /// git repository`. So it is the one kind whose stderr is preferred, and
    /// only when there is some. [`Display`](fmt::Display) prefers it too,
    /// after the program's name.
    ///
    /// Never quotes a credential, such as one in a remote's address.
    ///
    /// Every other kind is named by this program rather than by the process: a
    /// timeout, a cancellation, a spawn that never happened, an output limit,
    /// a wait that failed. Each of those carries captured stderr too, and
    /// quoting it would replace the only description of the fault with
    /// whatever the process last said before it - a timed-out `gh pr create`
    /// reported as an unrelated progress line, a `git fetch` this program
    /// killed on its deadline reported as `Receiving objects:  73% (…)`, and a
    /// git that never ran reported as whatever a previous one left behind.
    ///
    /// The guard is here rather than at the callers because it is not a
    /// property of either surface. It was written once, for `gh`, while the
    /// `git` caller quoted stderr for all six kinds under a comment claiming
    /// this very rule; one helper holding the whole rule is what stops the two
    /// from drifting apart again.
    pub fn reported_detail(&self) -> String {
        self.exit_reason().unwrap_or_else(|| self.to_string())
    }

    /// The line of stderr that explains an exit, fit to be shown.
    fn exit_reason(&self) -> Option<String> {
        if self.kind != ProcessFailureKind::Exit {
            return None;
        }
        self.stderr_reason()
    }

    /// The line of stderr most likely to say why the process failed: Git's
    /// `fatal:` or `error:`, or else the first that says anything of its own.
    /// SSH warns before it gives its reason, so of what it said the last.
    /// Fit to be shown: bounded, and without credentials.
    ///
    /// One line, because a process's stderr is regularly several: `gh`'s
    /// unauthenticated message alone is two sentences, and pasting a paragraph
    /// into a one-line notice shows the user neither.
    ///
    /// Whether it describes the fault at all depends on [`Self::kind`], which
    /// [`Self::reported_detail`] judges. `None` means the process said
    /// nothing, the only case in which its exit status is the best there is.
    pub fn stderr_reason(&self) -> Option<String> {
        let mut first = None;
        let mut last = None;
        let mut bare = None;
        for line in output::readable(&self.stderr) {
            if line.starts_with(output::UNREADABLE_REMOTE) && last.is_some() {
                first = last;
                break;
            }
            if output::is_git_progress(&line)
                || output::is_git_epilogue(&line)
                || output::is_decoration(&line)
            {
                bare.get_or_insert(line);
            } else if line.starts_with("fatal:") || line.starts_with("error:") {
                first = Some(line);
                break;
            } else {
                first.get_or_insert_with(|| line.clone());
                last = Some(line);
            }
        }
        let line = first.or(bare)?;
        Some(output::bounded(
            line.trim_start().to_owned(),
            FAILURE_DETAIL_LIMIT,
        ))
    }

    /// The start of stderr as one log entry of at most `limit` characters,
    /// without credentials.
    pub fn stderr_excerpt(&self, limit: usize) -> String {
        let mut excerpt = String::new();
        for line in output::readable(&self.stderr) {
            if !excerpt.is_empty() {
                excerpt.push('\n');
            }
            excerpt.push_str(&line);
            if excerpt.len() >= limit {
                break;
            }
        }
        if let Some((end, _)) = excerpt.char_indices().nth(limit) {
            excerpt.truncate(end);
        }
        excerpt
    }

    /// Everything the process printed that is kept, stdout then stderr, as
    /// lines a person can read: no credentials, escape sequences or
    /// overwritten progress. Bounded, keeping the start and more of the end.
    pub fn output_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = output::readable(&self.stdout)
            .chain(output::readable(&self.stderr))
            .collect();
        output::shorten(&mut lines);
        lines
    }

    /// This failure for a window on another computer. All the process printed
    /// is as it was, except for the lines that quote a credential, which are
    /// as [`Self::output_lines`] shows them.
    pub fn without_credentials(self) -> Self {
        // Only a process that ended by itself had all its output read.
        let cut = self.kind != ProcessFailureKind::Exit;
        Self {
            stdout: output::quoting_no_credential(&self.stdout, cut),
            stderr: output::quoting_no_credential(&self.stderr, cut),
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOutput {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl ProcessOutput {
    fn from_parts(status: ExitStatus, stdout: Vec<u8>, stderr: Vec<u8>) -> Self {
        Self {
            exit_code: status.code(),
            signal: exit_signal(&status),
            success: status.success(),
            stdout,
            stderr,
        }
    }

    pub fn require_success(self, program: &Path) -> Result<Self, ProcessFailure> {
        if self.success {
            Ok(self)
        } else {
            Err(ProcessFailure {
                kind: ProcessFailureKind::Exit,
                program: program.to_path_buf(),
                exit_code: self.exit_code,
                signal: self.signal,
                stdout: self.stdout,
                stderr: self.stderr,
                message: match (self.exit_code, self.signal) {
                    (Some(code), _) => format!("process exited with status {code}"),
                    (None, Some(signal)) => format!("process was terminated by signal {signal}"),
                    (None, None) => "process exited unsuccessfully".to_owned(),
                },
                started: true,
            })
        }
    }
}

/// Test resource gates can observe cancellation without a descriptor.
#[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEvent {
    Cancelled,
}

/// Cooperative cancellation shared between the UI operation and a blocking
/// process runner.
///
/// Cancellation is *pushed*, not polled. A runner registers a waker for the
/// duration of one blocking wait, so [`CancellationToken::cancel`] interrupts
/// it immediately. That is what allows the runner to block on the child
/// instead of waking on a timer to ask whether anything has happened yet.
/// [`CancellationToken::is_cancelled`] remains available for cheap checks
/// before launch and for executors that cannot register a waker.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<CancellationState>);

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    wakers: Mutex<Vec<(u64, CancellationNotifier)>>,
    next_waker: AtomicU64,
}

/// The process runner needs a typed event; resource gates only need a wake.
/// Bounded signals coalesce repeated notifications and never block cancellation.
#[derive(Debug)]
enum CancellationNotifier {
    #[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
    Process(mpsc::Sender<WaitEvent>),
    Signal(mpsc::SyncSender<()>),
    Descriptor(Arc<OwnedFd>),
    #[cfg(feature = "ui")]
    HangUp(std::os::unix::net::UnixStream),
    Child(CancellationToken),
}

impl CancellationNotifier {
    fn notify(&self) {
        match self {
            #[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
            Self::Process(sender) => {
                let _ = sender.send(WaitEvent::Cancelled);
            }
            Self::Signal(sender) => {
                let _ = sender.try_send(());
            }
            // A blocked read of it returns, and its peer sees it close.
            #[cfg(feature = "ui")]
            Self::HangUp(connection) => {
                let _ = connection.shutdown(std::net::Shutdown::Both);
            }
            Self::Child(token) => token.cancel(),
            Self::Descriptor(descriptor) => {
                let one = 1_u64;
                loop {
                    // SAFETY: the Arc retains this nonblocking eventfd or pipe; writing
                    // one u64 only wakes the executor and cannot block cancel.
                    let written = unsafe {
                        libc::write(
                            descriptor.as_raw_fd(),
                            (&one as *const u64).cast(),
                            std::mem::size_of::<u64>(),
                        )
                    };
                    if written >= 0
                        || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                    {
                        break;
                    }
                }
            }
        }
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        // Publish the flag before waking anyone, so a woken waiter is
        // guaranteed to observe it.
        if self.0.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        for (_, waker) in lock_wakers(&self.0).iter() {
            waker.notify();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// A token that is cancelled with this one while the guard is kept, and
    /// can be cancelled without it: for work that only some of an operation
    /// needs.
    pub fn child(&self) -> (Self, CancellationWaker<'_>) {
        let child = Self::new();
        let tie = self.register_notifier(CancellationNotifier::Child(child.clone()));
        if self.is_cancelled() {
            // Cancelled before the registration, which it didn't see.
            child.cancel();
        }
        (child, tie)
    }

    /// Registers a waker for the duration of one blocking wait. The returned
    /// guard deregisters it, so a long-lived token does not accumulate senders.
    #[cfg(all(any(test, feature = "test-support"), feature = "ui"))]
    pub fn register(&self, waker: mpsc::Sender<WaitEvent>) -> CancellationWaker<'_> {
        self.register_notifier(CancellationNotifier::Process(waker))
    }

    /// Registers a bounded wake signal for a blocking resource gate. Register
    /// before checking cancellation, then recheck the flag after every wake.
    /// A full channel already contains a wake, so cancelling never blocks.
    pub fn register_signal(&self, waker: mpsc::SyncSender<()>) -> CancellationWaker<'_> {
        self.register_notifier(CancellationNotifier::Signal(waker))
    }

    /// Closes `connection`, a handle to the one a caller is waiting on, when
    /// this is cancelled: its blocked read ends, and whoever was answering it
    /// can stop. Already cancelled, it closes at once.
    #[cfg(feature = "ui")]
    pub fn hang_up(&self, connection: std::os::unix::net::UnixStream) -> CancellationWaker<'_> {
        let waker = self.register_notifier(CancellationNotifier::HangUp(connection));
        if self.is_cancelled() {
            // Cancelled before the registration, which it didn't see.
            for (id, notifier) in lock_wakers(&self.0).iter() {
                if *id == waker.id {
                    notifier.notify();
                }
            }
        }
        waker
    }

    fn register_notifier(&self, notifier: CancellationNotifier) -> CancellationWaker<'_> {
        let id = self.0.next_waker.fetch_add(1, Ordering::Relaxed);
        lock_wakers(&self.0).push((id, notifier));
        CancellationWaker { state: &self.0, id }
    }
}

pub struct CancellationWaker<'token> {
    state: &'token CancellationState,
    id: u64,
}

impl Drop for CancellationWaker<'_> {
    fn drop(&mut self) {
        let mut wakers = lock_wakers(self.state);
        if let Some(index) = wakers.iter().position(|(id, _)| *id == self.id) {
            wakers.swap_remove(index);
        }
    }
}

/// A panic elsewhere must never be able to disable cancellation, and the
/// guarded vector has no invariant that a panic could leave broken.
fn lock_wakers(state: &CancellationState) -> MutexGuard<'_, Vec<(u64, CancellationNotifier)>> {
    state
        .wakers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether a streaming stdout consumer wants more chunks or is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamControl {
    Continue,
    Stop,
}

/// Result of executing a command whose stdout was consumed incrementally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedProcessOutput {
    /// Process exit details and captured stderr; `stdout` is empty because
    /// bytes were handed directly to the streaming callback.
    pub output: ProcessOutput,
    /// True when the streaming callback returned [`StreamControl::Stop`] and
    /// the child was terminated early without error.
    pub stopped_early: bool,
}

pub trait ProcessExecutor: Send + Sync {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure>;

    /// Executes `command`, feeding stdout chunks incrementally into `on_stdout`
    /// without buffering stdout in memory. Returning [`StreamControl::Stop`]
    /// ends the child cleanly and returns `Ok` with `stopped_early == true`.
    fn execute_streaming_stdout(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
        on_stdout: &mut dyn FnMut(&[u8]) -> StreamControl,
    ) -> Result<StreamedProcessOutput, ProcessFailure> {
        let output = self.execute(command, cancellation)?;
        let stopped_early = matches!(on_stdout(&output.stdout), StreamControl::Stop);
        Ok(StreamedProcessOutput {
            output: ProcessOutput {
                stdout: Vec::new(),
                ..output
            },
            stopped_early,
        })
    }
    /// Whether independent read-only commands may be dispatched concurrently
    /// through this executor. Real process executors support concurrent reads;
    /// deterministic FIFO test fakes override this to `false`.
    fn supports_concurrent_reads(&self) -> bool {
        true
    }
}

/// Runs commands as real child processes.
///
/// The caller multiplexes nonblocking pipes, pushed cancellation and the
/// original child's pidfd in one readiness wait. Ordinary commands create no
/// helper threads and have no timer polling latency. A bounded-cleanup fallback
/// retains one reaper only if SIGKILL cannot yet end a kernel-blocked task.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemProcessExecutor;

impl ProcessExecutor for SystemProcessExecutor {
    fn execute(
        &self,
        spec: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.execute_with_output_peer(spec, cancellation, None)
    }

    fn execute_streaming_stdout(
        &self,
        spec: &CommandSpec,
        cancellation: &CancellationToken,
        on_stdout: &mut dyn FnMut(&[u8]) -> StreamControl,
    ) -> Result<StreamedProcessOutput, ProcessFailure> {
        #[cfg(feature = "ui")]
        if crate::device_selection::is_remote() {
            return Err(process_failure(
                spec,
                ProcessFailureKind::Spawn,
                "remote commands must run through the selected daemon",
                false,
            ));
        }
        if cancellation.is_cancelled() {
            return Err(process_failure(
                spec,
                ProcessFailureKind::Cancelled,
                "operation was cancelled before launch",
                false,
            ));
        }
        poll::execute_streaming(spec, cancellation, None, on_stdout)
    }
}

impl SystemProcessExecutor {
    /// Runs a command that is this computer's own whichever device the
    /// window works on, such as the SSH client that reaches one.
    pub fn execute_here(&self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessFailure> {
        poll::execute(spec, &CancellationToken::new(), None)
    }

    /// Stop the child when the connection that would receive its reply closes.
    /// A peer can finish writing requests and continue reading the reply.
    pub fn execute_with_output_peer(
        &self,
        spec: &CommandSpec,
        cancellation: &CancellationToken,
        peer: Option<BorrowedFd<'_>>,
    ) -> Result<ProcessOutput, ProcessFailure> {
        #[cfg(feature = "ui")]
        if crate::device_selection::is_remote() {
            return Err(process_failure(
                spec,
                ProcessFailureKind::Spawn,
                "remote commands must run through the selected daemon",
                false,
            ));
        }
        if cancellation.is_cancelled() {
            return Err(process_failure(
                spec,
                ProcessFailureKind::Cancelled,
                "operation was cancelled before launch",
                false,
            ));
        }

        let hangup = peer.map(OutputHangup::new).transpose().map_err(|error| {
            process_failure(spec, ProcessFailureKind::Io, &error.to_string(), false)
        })?;
        poll::execute(spec, cancellation, hangup.as_ref())
    }
}

pub fn process_failure(
    spec: &CommandSpec,
    kind: ProcessFailureKind,
    message: &str,
    started: bool,
) -> ProcessFailure {
    ProcessFailure {
        kind,
        program: spec.program.clone(),
        exit_code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: Vec::new(),
        message: message.into(),
        started,
    }
}

#[cfg(unix)]
fn exit_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

/// Signals the process group led by `process_group`.
///
/// Callers must retain original process identity and keep the group leader
/// unreaped through every signal. Crate-internal so that
/// `cagents::lsp` reuses this single implementation — and its single `unsafe`
/// block — instead of declaring `kill` a second time; it is not public API.
#[cfg(unix)]
pub fn signal_process_group(process_group: u32, signal: i32) {
    unsafe extern "C" {
        #[link_name = "kill"]
        fn send_signal(pid: i32, signal: i32) -> i32;
    }

    // SAFETY: the child was created as the leader of a new process group, so a
    // negative PID targets exactly that group, and both signal numbers used
    // here are valid on the Linux target this application supports.
    unsafe {
        let _ = send_signal(process_group.cast_signed().wrapping_neg(), signal);
    }
}

/// This application only builds on Linux — `persistence` and `session` both
/// depend on Unix-only APIs — so there is no non-Unix process group to signal.
#[cfg(not(unix))]
pub fn signal_process_group(_process_group: u32, _signal: i32) {}

/// A sole-reaper waiter keeps the leader unreaped through every group signal.
/// Exit observation wakes the executor immediately; final reaping requires the
/// executor's permission after bounded pipe cleanup and output-limit checks.
struct GroupWaiter {
    group: u32,
    exit_source: mpsc::Receiver<io::Result<ExitStatus>>,
    release: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<io::Result<ExitStatus>>>,
    ownership: Arc<Mutex<bool>>,
    identity: Option<Arc<OwnedFd>>,
}

impl GroupWaiter {
    fn new(mut child: std::process::Child, identity: io::Result<OwnedFd>) -> Self {
        let group = child.id();
        // Establish authority before the caller can signal. An already reaped
        // Child may retain a cached status but no longer owns its numeric PID.
        let (identity, initial) = match identity {
            Ok(identity) => {
                let identity = Arc::new(identity);
                let initial = observe_child_exit(&identity, group, true);
                (Some(identity), initial)
            }
            Err(error) => {
                // Capture failed before this fresh Child was handed off or
                // reaped. Its still-reserved leader authorizes startup-only
                // cleanup; no later lifecycle signal may use numeric fallback.
                signal_process_group(group, SIGKILL);
                (None, Err(error))
            }
        };
        let observed_identity = identity.clone();
        let ownership = Arc::new(Mutex::new(initial.is_ok()));
        let authority = Arc::clone(&ownership);
        let (exit, exit_source) = mpsc::channel();
        let (release, permission) = mpsc::channel();
        let worker = thread::spawn(move || {
            let status = initial.and_then(|status| match status {
                Some(status) => Ok(status),
                None => observe_child_exit(
                    observed_identity.as_ref().expect("pinned child identity"),
                    group,
                    false,
                )?
                .ok_or_else(|| {
                    io::Error::other("blocking child exit observation returned no status")
                }),
            });
            if status.is_err() {
                *authority
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner()) = false;
            }
            // Queue status before wakeup. WNOWAIT still pins the leader here.
            let _ = exit.send(status);
            let _ = permission.recv();
            // Reaping and signalling share this lock, and permission only
            // arrives after the executor gives up all remaining group signals.
            let mut owned = authority
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *owned = false;
            drop(child.stdin.take());
            match observed_identity.as_ref() {
                Some(identity) => child_exit_status(identity, group, libc::WEXITED)?
                    .ok_or_else(|| io::Error::other("final child reap returned no status")),
                // Only initial capture failure reaches this branch. The fresh
                // Child has never been observed/reaped elsewhere, and startup
                // cleanup already sent its sole signal before spawning us.
                None => child.wait(),
            }
        });
        Self {
            group,
            exit_source,
            release: Some(release),
            worker: Some(worker),
            ownership,
            identity,
        }
    }

    fn signal(&self, signal: i32) -> bool {
        if self.release.is_none() {
            return false;
        }
        let mut owned = self
            .ownership
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !*owned {
            return false;
        }
        // Check the original capability, never whichever process currently has
        // this number. The sole reaper cannot run while this lock is held.
        if self
            .identity
            .as_ref()
            .is_none_or(|identity| observe_child_exit(identity, self.group, true).is_err())
        {
            *owned = false;
            return false;
        }
        signal_process_group(self.group, signal);
        true
    }

    fn finish(&mut self, observed_exit: bool) -> Option<String> {
        drop(self.release.take());
        if observed_exit {
            match self.worker.take().expect("owned child waiter").join() {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some(format!("final child reap failed: {error}")),
                Err(_) => Some("child waiter panicked".into()),
            }
        } else {
            None
        }
    }
}

impl Drop for GroupWaiter {
    fn drop(&mut self) {
        if self.release.is_some() {
            // Unwinding cannot release reaping authority ahead of a remaining
            // group kill. Ordinary completion disarms this through finish.
            self.signal(SIGKILL);
            drop(self.release.take());
        }
    }
}

fn observe_child_exit(
    identity: &OwnedFd,
    pid: u32,
    nonblocking: bool,
) -> io::Result<Option<ExitStatus>> {
    child_exit_status(
        identity,
        pid,
        libc::WEXITED | libc::WNOWAIT | if nonblocking { libc::WNOHANG } else { 0 },
    )
}

/// Group signals finish before the owned waiter's final reap permission.
fn terminate_process_group(
    waiter: &GroupWaiter,
    observed: Option<ExitStatus>,
) -> Option<ExitStatus> {
    if !waiter.signal(SIGTERM) {
        return observed;
    }
    let status = observed.or_else(|| {
        waiter
            .exit_source
            .recv_timeout(TERMINATION_GRACE)
            .ok()
            .and_then(Result::ok)
    });
    waiter.signal(SIGKILL);
    status.or_else(|| {
        waiter
            .exit_source
            .recv_timeout(CLEANUP_GRACE)
            .ok()
            .and_then(Result::ok)
    })
}

/// Cold setup failures use the same pinned identity and bounded exit waiter.
fn terminate_process_tree(
    child: std::process::Child,
    identity: io::Result<OwnedFd>,
) -> Option<ExitStatus> {
    let mut waiter = GroupWaiter::new(child, identity);
    let status = terminate_process_group(&waiter, None);
    if waiter.finish(status.is_some()).is_some() {
        None
    } else {
        status
    }
}

struct PipeRead {
    output: Vec<u8>,
    limit_exceeded: bool,
}

fn output_limit_message(
    stdout_exceeded: bool,
    stdout_limit: usize,
    stderr_exceeded: bool,
    stderr_limit: usize,
) -> String {
    match (stdout_exceeded, stderr_exceeded) {
        (true, true) => format!(
            "stdout exceeded its {stdout_limit}-byte limit and stderr exceeded its \
             {stderr_limit}-byte limit"
        ),
        (true, false) => format!("stdout exceeded its {stdout_limit}-byte limit"),
        (false, true) => format!("stderr exceeded its {stderr_limit}-byte limit"),
        (false, false) => "captured output exceeded its limit".into(),
    }
}

/// The start of `output`, in whole lines: half an address would hide that the
/// rest of it is a password.
fn failure_excerpt(mut output: Vec<u8>) -> Vec<u8> {
    if output.len() > FAILURE_EXCERPT_LIMIT {
        output.truncate(FAILURE_EXCERPT_LIMIT);
        if let Some(end) = output.iter().rposition(|byte| *byte == b'\n') {
            output.truncate(end + 1);
        }
    }
    output
}

/// `word` as one shell word, the same to a POSIX shell and to fish. Inside
/// single quotes fish reads `\\` and `\'` as escapes and a POSIX shell doesn't,
/// so backslashes, like the quotes themselves, are escaped between them.
pub fn shell_quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:=@+,%".contains(&byte))
    {
        word.to_owned()
    } else {
        let mut quoted = String::with_capacity(word.len() + 2);
        quoted.push('\'');
        for character in word.chars() {
            match character {
                '\'' => quoted.push_str(r"'\''"),
                '\\' => quoted.push_str(r"'\\'"),
                other => quoted.push(other),
            }
        }
        quoted.push('\'');
        quoted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_token_is_cancelled_with_its_parent_and_not_the_other_way() {
        let parent = CancellationToken::new();
        {
            let (child, _tie) = parent.child();
            child.cancel();
            assert!(!parent.is_cancelled());
        }
        let (child, _tie) = parent.child();
        parent.cancel();
        assert!(child.is_cancelled());
        assert!(parent.child().0.is_cancelled());
    }

    #[test]
    fn a_quoted_word_stays_one_word_in_a_posix_shell_and_in_fish() {
        assert_eq!(shell_quote("src/main.rs"), "src/main.rs");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(r"a\'b\"), r"'a'\\''\''b'\\''");
        for word in [
            "it's",
            r"a\'; echo two; echo \'b",
            r"ends\",
            "\\",
            "a\nb\\n",
            "$HOME `id`",
        ] {
            for shell in ["sh", "bash", "fish"] {
                let script = format!("printf %s {}", shell_quote(word));
                // Not every computer has fish.
                let Ok(output) = std::process::Command::new(shell)
                    .args(["-c", &script])
                    .output()
                else {
                    continue;
                };
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    word,
                    "{shell}: {script}"
                );
            }
        }
    }

    #[test]
    fn a_failed_exit_names_its_status_or_signal_rather_than_an_option() {
        let failure = |exit_code, signal| {
            ProcessOutput {
                exit_code,
                signal,
                success: false,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
            .require_success(Path::new("gh"))
            .unwrap_err()
            .to_string()
        };
        assert_eq!(failure(Some(1), None), "gh: process exited with status 1");
        assert_eq!(
            failure(None, Some(9)),
            "gh: process was terminated by signal 9"
        );
        assert_eq!(failure(None, None), "gh: process exited unsuccessfully");
    }

    #[test]
    fn a_failed_exit_is_described_by_what_the_process_said() {
        let failure = ProcessOutput {
            exit_code: Some(128),
            signal: None,
            success: false,
            stdout: b"progress\n".to_vec(),
            stderr: b"\nfatal: unable to access 'https://me:secret@example.invalid/a.git/'\n"
                .to_vec(),
        }
        .require_success(Path::new("git"))
        .unwrap_err();
        let said = "fatal: unable to access 'https://[redacted]@example.invalid/a.git/'";
        assert_eq!(failure.to_string(), format!("git: {said}"));
        assert_eq!(failure.reported_detail(), said);
        assert_eq!(failure.output_lines(), ["progress", said]);
        // Git says what it is about to do before it says why it couldn't.
        let worktree = |rest: &str| ProcessFailure {
            stderr: format!("Preparing worktree (new branch 'n')\n{rest}").into_bytes(),
            ..failure.clone()
        };
        assert_eq!(
            worktree("fatal: '/w/n' already exists\n").to_string(),
            "git: fatal: '/w/n' already exists"
        );
        assert_eq!(
            worktree("setup: npm is not installed\n").to_string(),
            "git: setup: npm is not installed"
        );
        assert_eq!(
            worktree("").to_string(),
            "git: Preparing worktree (new branch 'n')"
        );
        // SSH says why, and Git only that it was SSH.
        let ssh = |said: &str| ProcessFailure {
            stderr: format!(
                "{said}fatal: Could not read from remote repository.\n\n\
                 Please make sure you have the correct access rights\n\
                 and the repository exists.\n"
            )
            .into_bytes(),
            ..failure.clone()
        };
        assert_eq!(
            ssh("ssh: connect to host example.invalid port 22: Connection refused\r\n")
                .reported_detail(),
            "ssh: connect to host example.invalid port 22: Connection refused"
        );
        assert_eq!(
            ssh(
                "Warning: Permanently added 'example.invalid' (ED25519) to the list of known hosts.\r\n\
                 git@example.invalid: Permission denied (publickey).\r\n"
            )
            .reported_detail(),
            "git@example.invalid: Permission denied (publickey)."
        );
        assert_eq!(
            ssh("remote: \nremote: ========\nremote: \n\
                 remote: ERROR: The project could not be found.\n\
                 remote: \nremote: ========\nremote: \n")
            .reported_detail(),
            "remote: ERROR: The project could not be found."
        );
        assert_eq!(
            ssh("fatal: '/w/n' does not appear to be a git repository\n").reported_detail(),
            "fatal: '/w/n' does not appear to be a git repository"
        );
        assert_eq!(
            ssh("").reported_detail(),
            "fatal: Could not read from remote repository."
        );
        // Likewise a command Git ran in each submodule.
        assert_eq!(
            ProcessFailure {
                stderr: b"vendor/a: permission denied\n\
                          fatal: run_command returned non-zero status for vendor/a\n.\n"
                    .to_vec(),
                ..failure.clone()
            }
            .reported_detail(),
            "vendor/a: permission denied"
        );
        assert_eq!(
            ProcessFailure {
                stderr: b"fatal: run_command returned non-zero status for vendor/a\n.\n".to_vec(),
                ..failure.clone()
            }
            .reported_detail(),
            "fatal: run_command returned non-zero status for vendor/a"
        );
        assert_eq!(failure.stderr_excerpt(10), "fatal: una");
        // Every other kind is this program's to describe.
        let timed_out = ProcessFailure {
            kind: ProcessFailureKind::TimedOut,
            message: "operation timed out after 2s".into(),
            ..failure
        };
        assert_eq!(timed_out.to_string(), "git: operation timed out after 2s");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inherited_directory_survives_spec_drop_and_path_replacement() {
        use std::os::unix::fs::MetadataExt;
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("selected");
        std::fs::create_dir(&path).unwrap();
        let root = crate::fs_safety::Root::open(&path).unwrap();
        let metadata = root.metadata().unwrap();
        let retained = Arc::new(root.retained_directory().unwrap());
        let number = retained.as_raw_fd();
        let spec = CommandSpec::new("/bin/sh")
            .args(["-c", "exec /usr/bin/stat -Lc '%d:%i' \"$1\"", "fixture"])
            .arg(format!("/proc/self/fd/{number}"))
            .inherit_file(retained.clone())
            .unwrap();
        let clone = spec.clone();
        assert_eq!(spec, clone);
        let mut command = clone.to_command();
        drop(clone);
        drop(spec);
        drop(retained);
        drop(root);
        std::fs::rename(&path, temporary.path().join("original")).unwrap();
        std::fs::create_dir(&path).unwrap();
        let replacement = std::fs::metadata(&path).unwrap();
        assert_ne!(
            (metadata.dev(), metadata.ino()),
            (replacement.dev(), replacement.ino())
        );
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!("{}:{}", metadata.dev(), metadata.ino())
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inherited_file_keeps_parent_cloexec_and_distinct_descriptor_identity() {
        let temporary = tempfile::tempdir().unwrap();
        let original = Arc::new(std::fs::File::open(temporary.path()).unwrap());
        let duplicate = Arc::new(original.try_clone().unwrap());
        let descriptor = original.as_raw_fd();
        // SAFETY: fcntl only inspects the live, owned descriptor.
        let before = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        assert_ne!(before & libc::FD_CLOEXEC, 0);
        let spec = CommandSpec::new("/usr/bin/stat")
            .args(["-L", &format!("/proc/self/fd/{descriptor}")])
            .inherit_file(original.clone())
            .unwrap();
        let other = CommandSpec::new("/usr/bin/stat")
            .args(["-L", &format!("/proc/self/fd/{descriptor}")])
            .inherit_file(duplicate)
            .unwrap();
        assert_ne!(spec, other);
        assert!(spec.to_command().output().unwrap().status.success());
        // SAFETY: original still owns the descriptor after child execution.
        assert_eq!(unsafe { libc::fcntl(descriptor, libc::F_GETFD) }, before);
        for fd in [-1, 0, 1, 2] {
            assert!(validate_inherited_fd(fd).is_err());
        }
        assert!(validate_inherited_fd(descriptor).is_ok());
    }

    use std::fs;

    #[test]
    fn group_waiter_capture_failure_cleans_only_fresh_startup_child() {
        use std::os::unix::process::CommandExt;
        let child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let original = child_identity(&child).unwrap();
        let mut waiter = GroupWaiter::new(child, Err(io::Error::from_raw_os_error(libc::EMFILE)));
        assert_eq!(
            waiter
                .exit_source
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EMFILE)
        );
        assert!(!waiter.signal(SIGTERM));
        assert!(waiter.finish(true).is_none());
        assert_eq!(
            observe_child_exit(&original, waiter.group, true)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn group_waiter_retains_leader_and_cleans_owned_descendants() {
        use std::io::BufRead;
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        const MARKER: &str = "CAGENTS_EXECUTOR_GROUP_CHILD";
        const TEST: &str =
            "process::tests::group_waiter_retains_leader_and_cleans_owned_descendants";
        if std::env::var_os(MARKER).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(MARKER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}; {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("owned executor descendant cases completed")
            );
            return;
        }
        // Only this exact subprocess becomes a subreaper; parallel libtest
        // siblings retain their ordinary process-wide child ownership.
        assert_eq!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
            0
        );
        struct Descendant {
            identity: OwnedFd,
            pid: libc::pid_t,
            reaped: bool,
        }
        impl Drop for Descendant {
            fn drop(&mut self) {
                if !self.reaped {
                    unsafe {
                        libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            self.identity.as_raw_fd(),
                            SIGKILL,
                            std::ptr::null::<libc::siginfo_t>(),
                            0,
                        );
                        libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                    }
                }
            }
        }
        for lost in [false, true] {
            let script = r#"import os,signal,sys
r,w=os.pipe()
pid=os.fork()
if pid==0:
 os.close(r)
 if sys.argv[1]=='normal': signal.signal(signal.SIGTERM,signal.SIG_IGN)
 os.write(w,b'1'); os.close(w)
 while True: signal.pause()
os.close(w); os.read(r,1); os.close(r)
print(pid,flush=True)
sys.stdin.buffer.read(1)
sys.exit(7)
"#;
            let mut command = std::process::Command::new("/usr/bin/python3");
            command
                .args(["-c", script, if lost { "lost" } else { "normal" }])
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let mut child = command.spawn().unwrap();
            let identity = child_identity(&child).unwrap();
            let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let pid: libc::pid_t = line.trim().parse().unwrap();
            let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            assert!(raw >= 0);
            let mut descendant = Descendant {
                identity: unsafe { OwnedFd::from_raw_fd(raw) },
                pid,
                reaped: false,
            };
            child.stdin.take().unwrap().write_all(b"x").unwrap();
            if lost {
                assert_eq!(child.wait().unwrap().code(), Some(7));
            }
            let mut waiter = GroupWaiter::new(child, Ok(identity));
            let observed = waiter
                .exit_source
                .recv_timeout(Duration::from_secs(2))
                .unwrap();
            if lost {
                assert_eq!(observed.unwrap_err().raw_os_error(), Some(libc::ECHILD));
                assert!(terminate_process_group(&waiter, None).is_none());
                let mut poll = libc::pollfd {
                    fd: descendant.identity.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(
                    unsafe { libc::poll(&mut poll, 1, 100) },
                    0,
                    "lost authority must send neither TERM nor KILL"
                );
                assert!(waiter.finish(true).is_some());
            } else {
                let observed = observed.unwrap();
                assert_eq!(observed.code(), Some(7));
                assert_eq!(
                    observe_child_exit(waiter.identity.as_ref().unwrap(), waiter.group, true)
                        .unwrap()
                        .unwrap()
                        .code(),
                    Some(7),
                    "exit event must retain the unreaped leader"
                );
                assert_eq!(
                    terminate_process_group(&waiter, Some(observed))
                        .unwrap()
                        .code(),
                    Some(7)
                );
                assert!(waiter.finish(true).is_none());
                assert_eq!(
                    observe_child_exit(waiter.identity.as_ref().unwrap(), waiter.group, true)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::ECHILD)
                );
                assert!(
                    !waiter.signal(SIGKILL),
                    "final reap disarms all later signals"
                );
                let mut poll = libc::pollfd {
                    fd: descendant.identity.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                assert_eq!(unsafe { libc::poll(&mut poll, 1, 1000) }, 1);
                let mut raw_status = 0;
                assert_eq!(unsafe { libc::waitpid(pid, &mut raw_status, 0) }, pid);
                descendant.reaped = true;
                assert_eq!(ExitStatus::from_raw(raw_status).signal(), Some(SIGKILL));
            }
        }
        println!("owned executor descendant cases completed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an owned user/PID namespace and namespace-local PID allocation control"]
    fn group_waiter_refuses_a_kernel_reused_original_pid() {
        use std::os::unix::process::CommandExt;
        const MARKER: &str = "CAGENTS_EXECUTOR_REUSE_CHILD";
        const NAMESPACE: &str = "CAGENTS_EXECUTOR_OUTER_NAMESPACE";
        const TEST: &str = "process::tests::group_waiter_refuses_a_kernel_reused_original_pid";
        if std::env::var_os(MARKER).is_none() {
            let output = std::process::Command::new("/usr/bin/unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--pid",
                    "--fork",
                    "--mount-proc",
                ])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    TEST,
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(MARKER, "1")
                .env(NAMESPACE, fs::read_link("/proc/self/ns/pid").unwrap())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}; {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("original executor pidfd rejected recycled group")
            );
            return;
        }
        assert_eq!(std::process::id(), 1);
        assert_ne!(
            fs::read_link("/proc/self/ns/pid").unwrap().as_os_str(),
            std::env::var_os(NAMESPACE).unwrap()
        );
        fs::write("/proc/sys/kernel/ns_last_pid", b"199").unwrap();
        let mut original = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        assert_eq!(original.id(), 200);
        let identity = child_identity(&original).unwrap();
        assert!(original.wait().unwrap().success());
        fs::write("/proc/sys/kernel/ns_last_pid", b"199").unwrap();
        let mut victim = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        assert_eq!(victim.id(), 200);
        assert_eq!(unsafe { libc::getpgid(200) }, 200);
        let victim_identity = child_identity(&victim).unwrap();
        struct Cleanup(OwnedFd);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        self.0.as_raw_fd(),
                        SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    );
                }
            }
        }
        let cleanup = Cleanup(victim_identity);
        let mut waiter = GroupWaiter::new(original, Ok(identity));
        assert_eq!(
            waiter
                .exit_source
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(terminate_process_group(&waiter, None).is_none());
        assert!(waiter.finish(true).is_some());
        let mut poll = libc::pollfd {
            fd: cleanup.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 100) }, 0);
        assert!(victim.try_wait().unwrap().is_none());
        println!("original executor pidfd rejected recycled group PID/PGID=200");
        drop(cleanup);
        victim.wait().unwrap();
    }

    #[test]
    fn command_specs_have_finite_resource_defaults() {
        let command = CommandSpec::new("git");
        assert_eq!(command.timeout, Some(DEFAULT_COMMAND_TIMEOUT));
        assert_eq!(command.stdout_limit, DEFAULT_STDOUT_LIMIT);
        assert_eq!(command.stderr_limit, DEFAULT_STDERR_LIMIT);
    }

    #[cfg(unix)]
    #[test]
    fn executor_preserves_bounded_stdout_stderr_and_stdin() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "cat; printf warning >&2"])
            .stdin(b"hello".to_vec())
            .output_limits(5, 7)
            .timeout(Duration::from_secs(2));
        let output = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap();

        assert!(output.success);
        assert_eq!(output.stdout, b"hello");
        assert_eq!(output.stderr, b"warning");
    }

    #[cfg(unix)]
    #[test]
    fn stdout_limit_kills_process_group_and_returns_bounded_excerpt() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("descendant-survived");
        let ready = directory.path().join("descendant-started");
        let command = CommandSpec::new("/bin/sh")
            .args([
                OsString::from("-c"),
                OsString::from(
                    "(trap '' TERM; sleep 0.5; printf survived > \"$MARKER\") & \
                     printf ready > \"$READY\"; while :; do printf 0123456789; done",
                ),
            ])
            .env("MARKER", marker.as_os_str())
            .env("READY", ready.as_os_str())
            .output_limits(FAILURE_EXCERPT_LIMIT + 1024, 1024)
            .timeout(Duration::from_secs(2));

        let failure = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap_err();

        assert_eq!(failure.kind, ProcessFailureKind::OutputLimit);
        assert_eq!(failure.stdout.len(), FAILURE_EXCERPT_LIMIT);
        assert!(failure.stderr.len() <= 1024);
        assert!(failure.message.contains("stdout exceeded"));
        assert!(ready.exists(), "fixture did not launch its descendant");
        thread::sleep(Duration::from_millis(600));
        assert!(!marker.exists(), "descendant survived output-limit kill");
    }

    /// A hook may `setsid` a background process, which escapes the process
    /// group killed at the deadline while still holding the child's stdout and
    /// stderr. Nothing will ever close those pipes, so an executor that joins
    /// its reader threads unconditionally never returns — and the caller of a
    /// mutation is holding that repository's mutation lock while it
    /// waits.
    ///
    /// The bound is structural rather than timed: the pipe readers are woken by
    /// a descriptor, so this test fails by not producing a result at all rather
    /// than by being slower than some threshold.
    #[cfg(unix)]
    #[test]
    fn a_descendant_holding_a_pipe_cannot_outlive_the_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let holder = directory.path().join("holder.pid");
        let command = CommandSpec::new("/bin/sh")
            .args([
                OsString::from("-c"),
                // `setsid` puts the sleeper in its own session, so the process
                // group signalled at the deadline does not contain it, and it
                // inherits the stdout and stderr this executor is reading.
                // Darwin has no `setsid` command; its perl calls setsid(2).
                OsString::from(if cfg!(target_os = "macos") {
                    "perl -MPOSIX -e 'POSIX::setsid(); exec @ARGV' \
                        sh -c 'printf %s \"$$\" > \"$HOLDER\"; exec sleep 300' & exit 0"
                } else {
                    "setsid sh -c 'printf %s \"$$\" > \"$HOLDER\"; exec sleep 300' & exit 0"
                }),
            ])
            .env("HOLDER", holder.as_os_str())
            .timeout(Duration::from_millis(200));

        let (report, results) = mpsc::channel();
        thread::spawn(move || {
            let outcome = SystemProcessExecutor.execute(&command, &CancellationToken::new());
            let _ = report.send(outcome.map(|_| ()).map_err(|failure| failure.kind));
        });
        let outcome = results
            .recv_timeout(Duration::from_secs(20))
            .expect("the executor never returned while a descendant held its pipes");

        assert_eq!(outcome.unwrap_err(), ProcessFailureKind::TimedOut);

        // The sleeper is deliberately outside every group this executor may
        // signal, so the test is what has to end it.
        for _ in 0..200 {
            if let Ok(text) = fs::read_to_string(&holder)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                signal_process_group(pid, SIGKILL);
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    #[test]
    fn stderr_has_an_independent_capture_limit() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "while :; do printf 0123456789 >&2; done"])
            .output_limits(1024, 137)
            .timeout(Duration::from_secs(2));

        let failure = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap_err();

        assert_eq!(failure.kind, ProcessFailureKind::OutputLimit);
        assert!(failure.stdout.len() <= 1024);
        assert_eq!(failure.stderr.len(), 137);
        assert!(failure.message.contains("stderr exceeded"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_process_group_and_reaps_the_child() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("descendant-survived");
        let ready = directory.path().join("descendant-started");
        let command = CommandSpec::new("/bin/sh")
            .args([
                OsString::from("-c"),
                OsString::from(
                    "(trap '' TERM; sleep 1; printf survived > \"$MARKER\") & \
                     printf ready > \"$READY\"; \
                     trap '' TERM; while :; do sleep 1; done",
                ),
            ])
            .env("MARKER", marker.as_os_str())
            .env("READY", ready.as_os_str())
            .timeout(Duration::from_millis(500));

        let failure = SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap_err();

        assert_eq!(failure.kind, ProcessFailureKind::TimedOut);
        assert!(failure.message.contains("500ms"));
        assert!(ready.exists(), "fixture did not launch its descendant");
        thread::sleep(Duration::from_millis(700));
        assert!(!marker.exists(), "descendant survived timeout kill");
    }

    #[cfg(unix)]
    #[test]
    fn repeated_quick_commands_preserve_output_status_and_unregister_cancellation() {
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "printf quick; printf diagnostic >&2"])
            .timeout(Duration::from_secs(5));
        let cancellation = CancellationToken::new();

        for _ in 0..20 {
            let output = SystemProcessExecutor
                .execute(&command, &cancellation)
                .unwrap();
            assert!(output.success);
            assert_eq!(output.exit_code, Some(0));
            assert_eq!(output.signal, None);
            assert_eq!(output.stdout, b"quick");
            assert_eq!(output.stderr, b"diagnostic");
            assert!(lock_wakers(&cancellation.0).is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "wall-clock performance benchmark; run explicitly on an idle host"]
    fn quick_command_latency_benchmark() {
        // This diagnostic includes fork/exec and scheduler latency. The
        // deterministic readiness-wait tests cover the poll timeout policy.
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "exit 0"])
            .timeout(Duration::from_secs(5));
        let executor = SystemProcessExecutor;
        let cancellation = CancellationToken::new();

        let started = Instant::now();
        for _ in 0..20 {
            assert!(executor.execute(&command, &cancellation).unwrap().success);
        }
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(250),
            "20 trivial commands took {elapsed:?}, exceeding the 250 ms benchmark budget"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_interrupts_a_blocked_wait_immediately() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("started");
        let command = CommandSpec::new("/bin/sh")
            .args([
                OsString::from("-c"),
                OsString::from("printf ready > \"$READY\"; while :; do sleep 1; done"),
            ])
            .env("READY", ready.as_os_str())
            // Long enough that a timeout cannot be what ends this test.
            .timeout(Duration::from_secs(30));

        let cancellation = CancellationToken::new();
        let canceller = cancellation.clone();
        let waiter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready.exists() {
                assert!(Instant::now() < deadline, "fixture never started");
                thread::sleep(Duration::from_millis(5));
            }
            canceller.cancel();
        });

        let started = Instant::now();
        let failure = SystemProcessExecutor
            .execute(&command, &cancellation)
            .unwrap_err();
        let elapsed = started.elapsed();
        waiter.join().unwrap();

        assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
        assert!(failure.started);
        assert!(
            elapsed < Duration::from_secs(2),
            "cancellation took {elapsed:?}; the wait did not wake on it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_given_the_time_cleans_up_before_it_is_killed() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("started");
        let cleaned = directory.path().join("cleaned");
        let command = CommandSpec::new("/bin/sh")
            .args([
                OsString::from("-c"),
                OsString::from(
                    "trap 'sleep 0.5; printf done > \"$CLEANED\"; exit 1' TERM; \
                     printf ready > \"$READY\"; while :; do sleep 1; done",
                ),
            ])
            .env("READY", ready.as_os_str())
            .env("CLEANED", cleaned.as_os_str())
            .without_timeout()
            .termination_grace(Duration::from_secs(30));

        let cancellation = CancellationToken::new();
        let canceller = cancellation.clone();
        let waiter = thread::spawn(move || {
            crate::test_timing::eventually("the fixture starting", || ready.exists());
            canceller.cancel();
        });
        let failure = SystemProcessExecutor
            .execute(&command, &cancellation)
            .unwrap_err();
        waiter.join().unwrap();

        assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
        assert!(cleaned.exists(), "it was killed while it cleaned up");
    }

    #[test]
    fn cancellation_signals_coalesce_and_deregister_without_blocking() {
        let cancellation = CancellationToken::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.try_send(()).unwrap();
        let registration = cancellation.register_signal(sender);
        // A full bounded channel must not block cancel or require a receiver.
        cancellation.cancel();
        assert!(cancellation.is_cancelled());
        receiver.try_recv().unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        drop(registration);
        assert!(lock_wakers(&cancellation.0).is_empty());
    }

    #[test]
    fn cancellation_signals_wake_and_tolerate_disconnected_receivers() {
        let cancellation = CancellationToken::new();
        let (sender, receiver) = mpsc::sync_channel(1);
        let registration = cancellation.register_signal(sender);
        let (dead_sender, dead_receiver) = mpsc::sync_channel(1);
        drop(dead_receiver);
        let dead_registration = cancellation.register_signal(dead_sender);
        cancellation.cancel();
        receiver.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(registration);
        drop(dead_registration);
        assert!(lock_wakers(&cancellation.0).is_empty());
    }

    #[test]
    fn cancellation_wakers_do_not_accumulate_on_a_reused_token() {
        let cancellation = CancellationToken::new();
        let command = CommandSpec::new("/bin/sh")
            .args(["-c", "exit 0"])
            .timeout(Duration::from_secs(5));
        for _ in 0..3 {
            SystemProcessExecutor
                .execute(&command, &cancellation)
                .unwrap();
        }
        assert!(lock_wakers(&cancellation.0).is_empty());
    }
}
