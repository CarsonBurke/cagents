//! Terminal holders: one small process per terminal that owns its PTY and its
//! root process.
//!
//! The daemon keeps the emulator, but a holder is the root's parent and keeps
//! the PTY master open, which is what lets a terminal's life stop depending on
//! the daemon's. The daemon starts a holder by executing its own image with
//! [`ARGUMENT`]. The holder opens the PTY, spawns the root on it, and hands back
//! the master and a pin of the root over its control socket. From then on
//! the daemon reads, writes, resizes and signals through those descriptors
//! directly, so no terminal byte is ever relayed. The holder only reaps the
//! root, reports its wait status, and waits to be released.
//!
//! A discoverable holder that loses its daemon buffers output and waits for a
//! successor. Explicit release still hangs up the terminal. Older anonymous
//! holders retain their original release-on-disconnect behavior.
//!
//! A daemon that is being replaced can instead [detach](Holder::detach) a
//! holder. The holder then keeps its terminal running, holds the output that
//! arrives meanwhile, and listens on a socket for the replacement to
//! [`adopt`] the terminal: same PTY, same root, nothing restarted.
//!
//! Control messages are length-prefixed JSON, so a field added later is
//! ignored by a holder that predates it, and descriptors travel as
//! `SCM_RIGHTS` on a message's first byte.

mod launch;
mod orphans;
pub(super) use launch::CommandBuilder;
pub(super) use orphans::CUSTODY_MARKER_ENV;
mod watch;
use orphans::Orphans;
use watch::Watch;

use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender};
use portable_pty::{ExitStatus, PtySize};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    ChildExit, TerminalSize,
    conversation_reports::{Endpoint, PublishedEndpoint, Token},
    crash_history::History,
};
use crate::model::agent_recovery::reports::{REPORTER_ENV, SOCKET_ENV, TOKEN_ENV};
use crate::pinned_process::{PinnedChild, PinnedProcess, peer_credentials};
use crate::terminal::{
    SPAWN_START_TIMEOUT as START_TIMEOUT,
    holder::{self as registry, Record, Recovery},
};

/// The argument that makes an image serve as a holder. Deliberately not a
/// word a test filter or a person would type.
const ARGUMENT: &str = "--cagents-terminal-holder";
/// Protocol 1 holders could not be detached.
///
/// Stays as it is from here on, as does [`HISTORY_VERSION`]: a holder runs on
/// across updates and the way back, and an earlier version adopts no holder
/// with a later number. What a later one says besides is a field that an
/// earlier one leaves out.
const PROTOCOL: u32 = 5;
/// The holders a daemon can adopt: any that speak detaching.
const ADOPTABLE: std::ops::RangeInclusive<u32> = 2..=PROTOCOL;
/// Minimum qualified protocol for a registered holder to retain replay on
/// disconnect before the adopter sends CommitAdoption.
const PARKABLE: u32 = 5;
/// 2 replaced the history from launch with a ring and published baselines.
const HISTORY_VERSION: u32 = 2;
/// A spawn request carries the root's whole environment; nothing legitimate
/// comes near this.
const MAX_FRAME: u32 = 16 << 20;
/// Descriptors any one message may carry.
const MAX_DESCRIPTORS: usize = 5;
/// How long a released holder has to exit before it is killed. It exits as
/// soon as it reads the release, so this only bounds a wedged one.
const RELEASE_GRACE: Duration = Duration::from_millis(500);

/// What process listings show for a holder, within the kernel's 15 bytes.
const PROCESS_NAME: &std::ffi::CStr = c"cagents-holder";
/// Grace period for anonymous legacy handoffs. Registered holders retain
/// their live processes or completed result until explicit release.
const ADOPTION_GRACE: Duration = Duration::from_secs(15 * 60);
/// Output a detached holder keeps for its successor. Past this it stops
/// reading, so the terminal's writers block rather than lose anything.
const DETACHED_OUTPUT: usize = 1 << 20;
/// How long either side of a detach or an adoption waits on the other.
const HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// The most screen a detached holder keeps for its successor. With the
/// output it keeps, base64 in one frame, it stays within [`MAX_FRAME`].
pub(super) const MAX_SCREEN: usize = 8 << 20;

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Spawn {
        /// A postcard-encoded [`CommandBuilder`], base64 in the JSON. Its
        /// environment is keyed by `OsString`, which a JSON object cannot key
        /// by. Only a daemon sends this, and only to a holder it just started
        /// from its own image, so a binary encoding cannot straddle versions.
        command: String,
        size: PtySize,
        #[serde(default)]
        recovery: Option<Recovery>,
        #[serde(default)]
        isolate_codex_tmp: bool,
        // A managed launch carries this identity and one directory right.
        #[serde(default)]
        launch_directory: Option<crate::agent_execution::DirectoryIdentity>,
        #[serde(default)]
        report_endpoint: Option<PublishedEndpoint>,
    },
    Publish {
        residence: Option<PublishedResidence>,
    },
    /// The daemon no longer needs the terminal. The holder exits, closing its
    /// master; any process still on the terminal is hung up.
    Release,
    /// A fresh launch failed before its worker could take custody.
    /// Release only if the holder has independently confirmed an empty family.
    ReleaseFailedStart,
    /// Sent only after checked family termination or a drained completed PTY.
    ReleaseProved,
    /// Final bounded emulator image, retained only after the root exits.
    CacheScreen { screen: String, screen_lost: bool },
    /// The successor allocated its parser and can now own the replay bytes.
    CommitAdoption,
    /// The daemon is going away without ending the terminal. The holder
    /// listens on `socket` for a successor and answers [`Report::Detached`].
    Detach {
        socket: PathBuf,
        /// What the daemon last showed of the terminal, base64, for the
        /// successor to show again. Opaque to the holder.
        screen: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parser_size: Option<TerminalSize>,
    },
    /// A successor, connected to a detached holder's socket, takes the
    /// terminal over. Answered with [`Report::Attached`].
    Inspect {
        proof: crate::model::HostSessionProof,
        /// An observation of current custody does not import earlier owners.
        #[serde(default)]
        omit_history: bool,
        #[serde(default)]
        archive_reference: bool,
        #[serde(default)]
        history_version: u32,
        /// Older macOS daemons send `history_version == 2` without popping a
        /// history descriptor on Darwin. Only send or advertise Darwin crash
        /// history when the caller opts in.
        #[serde(default)]
        macos_history: bool,
    },
    Attach {
        protocol: u32,
        #[serde(default)]
        recovery: Option<Recovery>,
        #[serde(default)]
        protect_replay: bool,
        #[serde(default)]
        history_version: u32,
        #[serde(default)]
        macos_history: bool,
        #[serde(default)]
        conversation_reports: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct ExitedSurvivor {
    pid: libc::pid_t,
    #[serde(default)]
    group: libc::pid_t,
    start: u64,
}

#[derive(Debug, Serialize, Deserialize)]
enum Report {
    Prepared {
        pid: libc::pid_t,
    },
    ScreenCached,
    AdoptionCommitted,
    /// Protocol 5 carries PTY master, root pin, and original launch directory.
    Started {
        protocol: u32,
        pid: libc::pid_t,
        #[serde(default)]
        launch_directory: Option<crate::agent_execution::DirectoryIdentity>,
        /// See [`RootPin`]; Linux leaves it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_started: Option<u64>,
        /// Whether the holder adopts its root's descendants' orphans, so the
        /// terminal's family stays within its process tree. Older holders
        /// leave it out.
        #[serde(default)]
        adopts_orphans: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report_token: Option<Token>,
    },
    Failed(String),
    /// The root's raw wait status, reported once, after the holder reaps it.
    Exited {
        wait_status: libc::c_int,
        /// Live family members observed while the root was still unreaped
        /// (macOS, where no subreaper holds orphans). Older holders omit this.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        survivors: Vec<ExitedSurvivor>,
    },
    /// The holder listens for a successor; this connection ends here.
    Detached,
    Inspected {
        record: Record,
        recovery: Box<Recovery>,
        screen_lost: bool,
        #[serde(default)]
        protects_replay: bool,
        #[serde(default)]
        archives_history: bool,
    },
    /// Carries the PTY master, then a pin of the root, to a successor.
    Attached {
        protocol: u32,
        pid: libc::pid_t,
        /// The root's raw wait status, when it exited while detached.
        exited: Option<libc::c_int>,
        /// The screen the previous daemon detached with, base64.
        screen: String,
        /// Output that arrived while detached, base64. Output after it is
        /// still unread on the terminal.
        output: String,
        #[serde(default)]
        screen_lost: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replay_history: bool,
        #[serde(default)]
        launch_directory: Option<crate::agent_execution::DirectoryIdentity>,
        /// See [`RootPin`]; Linux leaves it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_started: Option<u64>,
        /// As in [`Report::Started`].
        #[serde(default)]
        adopts_orphans: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        report_token: Option<Token>,
        /// Live family members observed while the exited root was still
        /// unreaped (macOS). Older holders omit this.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        exited_survivors: Vec<ExitedSurvivor>,
        /// Whether the terminal's start failed and what it had started was
        /// never confirmed gone, so its successor waits for the survivors.
        /// Older holders omit this.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        failed_start: bool,
    },
}

/// How a holder hands the daemon a pin of its root, which it alone can reap.
///
/// * Linux sends a pidfd for the root alongside the PTY master.
/// * Darwin cannot send a kqueue over a socket, so the holder reports when its
///   root started instead. The holder reads that while the root is its
///   unreaped child, so with the pid it names the root exactly, and the
///   daemon pins whatever process holds the pid only if it started then.
///   A root that has gone meanwhile pins as gone, and is never signalled.
struct RootPin;

impl RootPin {
    /// The descriptors that carry the pin, after the PTY master.
    #[cfg(target_os = "linux")]
    fn rights(root: &PinnedProcess) -> Vec<std::os::fd::BorrowedFd<'_>> {
        vec![root.exit_readiness()]
    }

    #[cfg(target_os = "macos")]
    fn rights(_root: &PinnedProcess) -> Vec<std::os::fd::BorrowedFd<'_>> {
        Vec::new()
    }

    #[cfg(target_os = "linux")]
    fn started(_root: &PinnedProcess) -> Option<u64> {
        None
    }

    #[cfg(target_os = "macos")]
    fn started(root: &PinnedProcess) -> Option<u64> {
        Some(root.started_ticks())
    }

    /// The pin a holder sent: the descriptor right after the master on Linux.
    #[cfg(target_os = "linux")]
    fn receive(
        pid: libc::pid_t,
        _started: Option<u64>,
        descriptors: &mut std::vec::IntoIter<OwnedFd>,
    ) -> Result<PinnedProcess, String> {
        let pidfd = descriptors
            .next()
            .ok_or("terminal holder did not send its root's pidfd")?;
        Ok(PinnedProcess::from_pidfd(pid as u32, pidfd))
    }

    #[cfg(target_os = "macos")]
    fn receive(
        pid: libc::pid_t,
        started: Option<u64>,
        _descriptors: &mut std::vec::IntoIter<OwnedFd>,
    ) -> Result<PinnedProcess, String> {
        let started = started.ok_or("terminal holder did not report when its root started")?;
        PinnedProcess::open_started(pid as u32, started)
            .map_err(|error| format!("pin terminal root: {error}"))
    }
}

/// A terminal whose PTY and root a holder owns.
pub(super) struct Held {
    pub(super) master: PtyMaster,
    pub(super) child: HeldChild,
    pub(super) holder: Holder,
    pub(super) launch_directory: Option<LaunchDirectoryPin>,
    pub(super) history: Option<Arc<History>>,
    pub(super) conversation_reports: Option<(Token, OwnedFd)>,
}

pub(super) type LaunchDirectoryPin = (crate::agent_execution::DirectoryIdentity, Arc<File>);

/// Validate the physical launch directory, never resolving a caller pathname.
pub(super) fn checked_launch_directory(
    identity: crate::agent_execution::DirectoryIdentity,
    file: Arc<File>,
) -> Result<LaunchDirectoryPin, String> {
    let metadata = file
        .metadata()
        .map_err(|error| format!("inspect launch directory: {error}"))?;
    if !metadata.is_dir()
        || crate::agent_execution::DirectoryIdentity::from_metadata(&metadata) != identity
    {
        return Err(
            "terminal launch directory descriptor does not match its original identity".into(),
        );
    }
    // SAFETY: F_GETFD inspects this live, owned descriptor without mutation.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 || flags & libc::FD_CLOEXEC == 0 {
        return Err("terminal launch directory descriptor is not close-on-exec".into());
    }
    Ok((identity, file))
}

fn pin_launch_directory(command: &CommandBuilder) -> Result<LaunchDirectoryPin, String> {
    let directory = match command.get_cwd() {
        Some(directory) => PathBuf::from(directory),
        None => match command.get_env("HOME").and_then(|home| home.to_str()) {
            Some(home) => PathBuf::from(home),
            None => {
                // Match portable-pty's default-home selection in this execed
                // holder. Production recipes always set an explicit cwd.
                let user = unsafe { libc::getpwuid(libc::getuid()) };
                if user.is_null() {
                    PathBuf::from("/")
                } else {
                    PathBuf::from(
                        unsafe { std::ffi::CStr::from_ptr((*user).pw_dir) }
                            .to_str()
                            .map_err(|_| "terminal home is not UTF-8")?,
                    )
                }
            }
        },
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::fs_safety::DIRECTORY_HANDLE | libc::O_CLOEXEC)
        .open(&directory)
        .map_err(|error| {
            format!(
                "pin terminal launch directory {}: {error}",
                directory.display()
            )
        })?;
    let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
        &file.metadata().map_err(|error| error.to_string())?,
    );
    checked_launch_directory(identity, Arc::new(file))
}

/// Called only inside the dedicated execed holder, before it starts threads
/// or the PTY root. Relative executable and PATH lookups then use '.' rather
/// than /proc/self/fd/N, whose fd portable-pty closes before exec.
fn enter_launch_directory(
    command: &mut CommandBuilder,
    pin: &LaunchDirectoryPin,
) -> Result<(), String> {
    checked_launch_directory(pin.0, Arc::clone(&pin.1))?;
    // SAFETY: the directory File is pinned and this holder has its own cwd.
    if unsafe { libc::fchdir(pin.1.as_raw_fd()) } != 0 {
        return Err(format!(
            "enter pinned terminal launch directory: {}",
            io::Error::last_os_error()
        ));
    }
    command.cwd(".");
    Ok(())
}

/// Starts a holder that spawns `command` on a new PTY of `size`. The root's
/// exit is delivered to `exits`, once.
#[cfg(test)]
pub(super) fn spawn(
    command: CommandBuilder,
    size: PtySize,
    exits: Sender<ChildExit>,
) -> Result<Held, String> {
    spawn_recoverable(command, size, exits, None, false, None)
}

pub(super) fn spawn_recoverable(
    command: CommandBuilder,
    size: PtySize,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
    isolate_codex_tmp: bool,
    launch_directory: Option<Arc<File>>,
) -> Result<Held, String> {
    let reservation = crate::daemon::child_reaper::reserve()
        .map_err(|error| format!("reserve terminal holder child custody: {error}"))?;
    spawn_reserved(
        command,
        size,
        exits,
        recovery,
        isolate_codex_tmp,
        launch_directory,
        reservation,
    )
}

pub(super) fn spawn_reserved(
    mut command: CommandBuilder,
    size: PtySize,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
    isolate_codex_tmp: bool,
    launch_directory: Option<Arc<File>>,
    reservation: crate::daemon::child_reaper::Reservation,
) -> Result<Held, String> {
    let launch_directory = launch_directory
        .map(|directory| {
            let identity = crate::agent_execution::DirectoryIdentity::from_metadata(
                &directory.metadata().map_err(|error| error.to_string())?,
            );
            checked_launch_directory(identity, directory)
        })
        .transpose()?;
    let recovery = recovery.map(Recovery::compact_history).transpose()?;
    let expected_directory = launch_directory.as_ref().map(|pin| pin.0);
    let directory_fd = launch_directory.as_ref().map(|pin| pin.1.as_fd());
    #[cfg(test)]
    let fixture_runtime = command.get_env("XDG_RUNTIME_DIR").map(PathBuf::from);
    // Bind the conversation report socket in the daemon before spawning the
    // holder so its Drop guard retires the `report-*` file if the holder is
    // force-killed before startup is granted.
    let mut report_endpoint = if command.get_env(REPORTER_ENV).is_some() {
        #[cfg(test)]
        let directory = match &fixture_runtime {
            Some(runtime) => Ok(runtime.join(crate::instance::runtime_subdirectory())),
            None => crate::daemon::RuntimePaths::discover()
                .map(|paths| paths.directory)
                .map_err(io::Error::other),
        };
        #[cfg(not(test))]
        let directory = crate::daemon::RuntimePaths::discover()
            .map(|paths| paths.directory)
            .map_err(io::Error::other);
        match directory.and_then(|directory| Endpoint::bind_in(&directory, &mut command)) {
            Ok(endpoint) => Some(endpoint),
            Err(error) => {
                command.env_remove(REPORTER_ENV);
                command.env_remove(SOCKET_ENV);
                command.env_remove(TOKEN_ENV);
                tracing::debug!(
                    %error,
                    "Conversation reporting is unavailable for this terminal"
                );
                None
            }
        }
    } else {
        None
    };
    // Every image that can start a holder has to be able to serve as one.
    // Referencing the initializer keeps the linker from discarding the object
    // that holds its entry. Not the entry itself: Apple's linker turns
    // `__mod_init_func` entries into `__init_offsets` and leaves the entry no
    // address to reference.
    std::hint::black_box(serve_if_requested as extern "C" fn());

    let (control, remote) =
        UnixStream::pair().map_err(|error| format!("create terminal holder socket: {error}"))?;
    let remote_fd = remote.as_raw_fd();
    // Held until the spawn below has executed it.
    let image = crate::process::own_image()
        .map_err(|error| format!("prepare terminal holder image: {error}"))?;
    let mut process = Command::new(image.path());
    #[cfg(test)]
    if let Some(runtime) = &fixture_runtime {
        process.env("XDG_RUNTIME_DIR", runtime);
    }
    process
        .arg0(PROCESS_NAME.to_str().expect("the holder name is ASCII"))
        .arg(ARGUMENT)
        .arg(remote_fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe calls run between fork and exec. The
    // holder leads its own session, so nothing aimed at the daemon's process
    // group or terminal reaches it, and it inherits exactly one descriptor:
    // a holder can outlive whatever else the daemon had open.
    unsafe {
        process.pre_exec(move || {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::setsid() == -1 || libc::fcntl(remote_fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The root inherits the holder's limit.
    crate::descriptor_limit::inherit(&mut process);
    // `own_image` runs this image even after an upgrade has replaced the file
    // it was loaded from, so a holder always matches its daemon.
    let process = spawn_original(&mut process, reservation)
        .map_err(|error| format!("start terminal holder: {error}"))?;
    drop(remote);
    // The holder is this daemon's unreaped child until `Holder` reaps it.
    let pin = PinnedChild::of(&process.child);
    let mut holder = Holder::new(control, Some(process));
    // Preserve the captured pin in the cleanup owner before any other
    // fallible setup step can return through Holder::drop.
    holder.pin =
        Some(HolderPin::Child(pin.map_err(|error| {
            format!("watch terminal holder: {error}")
        })?));
    let registered_id = recovery.as_ref().map(|recovery| recovery.source.id);
    let owner = registry::Process::read(holder.process.as_ref().unwrap().child.id() as i32)
        .map_err(|error| error.to_string())?;
    holder.registered = recovery.is_some();

    #[cfg(test)]
    let command_for_test_stalls = command
        .get_env("CAGENTS_TEST_STALL_TERMINAL_PREPARATION")
        .is_some();
    let command = postcard::to_stdvec(&command)
        .map(|command| STANDARD.encode(command))
        .map_err(|error| format!("encode terminal command: {error}"))?;
    #[cfg(test)]
    let timeout = if command_for_test_stalls {
        Duration::from_secs(5)
    } else {
        START_TIMEOUT
    };
    #[cfg(not(test))]
    let timeout = START_TIMEOUT;
    let deadline = Instant::now() + timeout;
    let receive_start = |control: &UnixStream| {
        crate::descriptor_frame::receive_json_with_fds_until::<Report>(
            control,
            deadline,
            MAX_FRAME as usize,
            MAX_DESCRIPTORS,
            crate::descriptor_frame::FrameByteOrder::LittleEndian,
        )
    };
    let mut spawn_fds = Vec::new();
    if let Some(fd) = directory_fd {
        spawn_fds.push(fd);
    }
    let published_report = report_endpoint.as_ref().map(Endpoint::publication);
    let published_report = published_report.map(|(published, fd)| {
        spawn_fds.push(fd);
        published
    });
    let prepared = crate::descriptor_frame::send_json_with_fds_until(
        &holder.control,
        &Request::Spawn {
            command,
            size,
            recovery,
            isolate_codex_tmp,
            launch_directory: expected_directory,
            report_endpoint: published_report,
        },
        &spawn_fds,
        deadline,
        MAX_FRAME as usize,
        3,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .and_then(|()| receive_start(&holder.control));
    let pid = match prepared {
        Ok((Report::Prepared { pid }, descriptors)) if descriptors.is_empty() => pid,
        Ok((Report::Failed(message), _)) => return Err(message),
        outcome => {
            return Err(outcome.err().map_or_else(
                || "terminal holder answered out of turn".into(),
                |error| format!("start terminal holder: {error}"),
            ));
        }
    };
    let mut residence = match registered_id
        .map(|id| {
            #[cfg(test)]
            let directory = match fixture_runtime {
                Some(runtime) => runtime
                    .join(crate::instance::runtime_subdirectory())
                    .join("holders"),
                None => registry::directory()?,
            };
            #[cfg(not(test))]
            let directory = registry::directory()?;
            Residence::create(directory, id, owner.clone(), pid)
        })
        .transpose()
    {
        Ok(residence) => residence,
        Err(error) => {
            return Err(format!("register terminal holder: {error}"));
        }
    };

    // The daemon owns the exclusive registration up to this grant.
    let published = Request::Publish {
        residence: residence.as_ref().map(Residence::publication),
    };
    let listener = residence
        .as_ref()
        .map(|residence| residence.listener.as_fd());
    if let Err(error) = crate::descriptor_frame::send_json_with_fds_until(
        &holder.control,
        &published,
        listener.as_slice(),
        deadline,
        MAX_FRAME as usize,
        1,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    ) {
        return Err(format!("publish terminal holder: {error}"));
    }
    // The descriptor frame carries no authority to run. A successful
    // one-byte write commits the handoff even if the deadline elapses just
    // after the kernel delivers the byte.
    let grant = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(io::ErrorKind::TimedOut.into())
        .and_then(|remaining| {
            crate::descriptor::set_write_timeout_or_hangup(&holder.control, Some(remaining))
        })
        .and_then(|()| (&holder.control).write_all(b"G"));
    if let Err(error) = grant {
        return Err(format!("grant terminal holder startup: {error}"));
    }
    holder.awaiting_grant = false;
    if let Some(mut endpoint) = report_endpoint.take() {
        endpoint.disarm_retirement();
    }
    let freeze_scope = residence.as_mut().map(|residence| {
        residence.retire_on_drop = false;
        let scope = super::close_processes::FreezeScope::from_record(
            residence.directory.clone(),
            &residence.record,
        );
        holder.record = Some(residence.record.clone());
        holder.directory = Some(residence.directory.clone());
        holder.fresh_start_pending = true;
        scope
    });
    let (report, mut descriptors) = receive_start(&holder.control)
        .map_err(|error| format!("start terminal holder: {error}"))?;
    // The holder answers only once it has taken its listener off the socket.
    // Until then Darwin can find no process that has the listener open, and
    // may shut it down: every daemon that connects later is then hung up on.
    drop(residence);
    let (pid, launch_directory, root_started, adopts_orphans, report_token) = match report {
        Report::Started {
            protocol,
            pid,
            launch_directory,
            root_started,
            adopts_orphans,
            report_token,
        } if protocol == PROTOCOL => (
            pid,
            launch_directory,
            root_started,
            adopts_orphans,
            report_token,
        ),
        Report::Started { protocol, .. } => {
            return Err(format!(
                "terminal holder speaks protocol {protocol}, expected {PROTOCOL}"
            ));
        }
        Report::Failed(message) => {
            // The holder refused startup without a registered terminal.
            holder.finish_fresh_start();
            return Err(message);
        }
        _ => return Err("terminal holder answered out of turn".into()),
    };
    crate::daemon::process_scope::warn_if_shared(owner.pid as u32, pid as u32);
    holder.protocol = PROTOCOL;
    if holder
        .record
        .as_ref()
        .is_some_and(|record| record.root.pid != pid)
    {
        return Err("New terminal holder evidence does not match its prepared root".into());
    }
    if expected_directory.is_some() && launch_directory != expected_directory {
        return Err("Terminal holder acknowledged a different launch directory".into());
    }
    let conversation_reports = offered_reports(report_token, &mut descriptors)?;
    let history = offered_history(&mut descriptors).map_err(|error| error.to_string())?;
    watched(
        holder,
        pid,
        root_started,
        descriptors,
        None,
        Vec::new(),
        false,
        exits,
        launch_directory,
        adopts_orphans,
        history,
        conversation_reports,
        freeze_scope,
    )
}

/// Resources prepared for a terminal worker after attaching to a holder.
pub(super) struct Adopted {
    pub(super) held: Held,
    /// The screen its previous daemon detached with.
    pub(super) screen: Vec<u8>,
    /// Output that followed that screen, which precedes anything still
    /// unread on the terminal.
    pub(super) output: Vec<u8>,
    pub(super) screen_lost: bool,
    pub(super) replay_history: bool,
}

/// An authenticated registered terminal whose holder still owns the replay.
/// Dropping this attachment closes control without acknowledging adoption or
/// releasing the original process. The PTY descriptors stay private while
/// parked, so a caller cannot drain output or write to the terminal.
pub(super) struct ParkedAdoption(Adopted);

pub(super) enum Attachment {
    Parked(ParkedAdoption),
    Legacy(Adopted),
}

impl Attachment {
    pub(super) fn into_worker(self) -> Adopted {
        match self {
            Self::Parked(ParkedAdoption(adopted)) | Self::Legacy(adopted) => adopted,
        }
    }
}

impl ParkedAdoption {
    pub(super) fn prepare_worker(self) -> Adopted {
        self.0
    }
}

/// Attaches to a terminal a previous daemon
/// [detached](Holder::detach) onto `socket`. A root that exited meanwhile
/// has its exit delivered to `exits` straight away.
#[cfg(test)]
fn adopt(socket: &Path, exits: Sender<ChildExit>) -> Result<Adopted, String> {
    adopt_recoverable(socket, exits, None)
}

#[cfg(test)]
fn adopt_recoverable(
    socket: &Path,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
) -> Result<Adopted, String> {
    attach(socket, exits, recovery).map(Attachment::into_worker)
}

pub(super) fn attach(
    socket: &Path,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
) -> Result<Attachment, String> {
    attach_with_replay_protection(
        socket,
        exits,
        recovery,
        cfg!(target_os = "macos"),
        false,
        HISTORY_VERSION,
    )
}

pub(super) fn attach_parked(
    socket: &Path,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
) -> Result<ParkedAdoption, String> {
    match attach_with_replay_protection(socket, exits, recovery, true, true, HISTORY_VERSION)? {
        Attachment::Parked(parked) => Ok(parked),
        Attachment::Legacy(_) => Err("The registered terminal holder cannot park replay".into()),
    }
}

fn attach_with_replay_protection(
    socket: &Path,
    exits: Sender<ChildExit>,
    recovery: Option<Recovery>,
    protect_replay: bool,
    require_registered: bool,
    history_version: u32,
) -> Result<Attachment, String> {
    let evidence = crate::daemon::holder_registry::recovery_candidate(
        socket,
        crate::daemon::holder_registry::Kind::Terminal,
    )?;
    if require_registered && (evidence.is_none() || recovery.is_none()) {
        return Err("Parking a terminal requires an authenticated registered holder".into());
    }
    let mut original_role = None;
    let recovery = match (&evidence, recovery) {
        (Some(record), Some(recovery)) => {
            let cross_role = record.application != crate::instance::APPLICATION_ID;
            let proof = recovery
                .source
                .continuity
                .live_proof()
                .ok_or(if cross_role {
                    "Cross-role adoption has no successor proof"
                } else {
                    "Adoption has no successor proof"
                })?;
            let (current, archives_history) = match take_cached_inspection(socket, record, &proof) {
                Some(cached) => cached,
                None => {
                    let (current, _, _, archives_history) =
                        inspect_replay(socket, record, &proof, false)?;
                    (current, archives_history)
                }
            };
            if cross_role {
                if recovery.execution_recipe != current.execution_recipe
                    || recovery.execution_environment != current.execution_environment
                    || recovery.source.launch != current.source.launch
                    || (recovery.source != current.source
                        && !recovery.previous_sources.contains(&current.source))
                {
                    return Err(
                        "Cross-role adoption does not retain the holder's exact issued source"
                            .into(),
                    );
                }
                original_role = crate::daemon::holder_registry::OriginalRole::authenticated(
                    record,
                    &current
                        .source
                        .continuity
                        .live_proof()
                        .ok_or("Original holder source has no proof")?,
                    &proof,
                )?;
            }
            Some(prepare_registered_adoption_from(
                record,
                &proof,
                recovery,
                current,
                archives_history,
            )?)
        }
        (Some(record), None) => {
            invalidate_cached_inspection(socket, record.terminal);
            if record.application != crate::instance::APPLICATION_ID {
                return Err("Cross-role adoption requires issued recovery lineage".into());
            }
            None
        }
        (None, recovery) => recovery,
    };
    if evidence
        .as_ref()
        .is_some_and(|record| !record.holder.is_current() || recovery.is_none())
    {
        return Err("holder adoption requires matching live process evidence and lineage".into());
    }
    let failed =
        |error: io::Error| format!("adopt terminal holder at {}: {error}", socket.display());
    let deadline = Instant::now() + HANDOVER_TIMEOUT;
    let control =
        crate::daemon::holder_registry::connect_until(socket, deadline).map_err(failed)?;
    let peer = peer_credentials(&control).map_err(failed)?;
    if evidence.as_ref().is_some_and(|record| {
        i64::from(peer.pid) != i64::from(record.holder.pid)
            || !record.holder.is_current()
            || recovery.is_none()
    }) {
        return Err("holder adoption requires matching live process evidence and lineage".into());
    }
    // SAFETY: getuid cannot fail.
    if peer.uid != unsafe { libc::getuid() } {
        return Err(format!(
            "adopt terminal holder at {}: it belongs to another user",
            socket.display()
        ));
    }
    let pin = match &evidence {
        // Darwin names only a candidate pid, so pin the process the evidence
        // recorded: a later one holding that pid pins as gone.
        #[cfg(target_os = "macos")]
        Some(record) => PinnedProcess::open_started(peer.pid, record.holder.start),
        _ => PinnedProcess::socket_peer(&control, peer.pid),
    }
    .map_err(failed)?;
    let mut holder = Holder::new(control, None);
    // A refused or malformed handshake grants no authority to release it.
    holder.detached = true;
    holder.pin = Some(HolderPin::Adopted(pin));
    let request = Request::Attach {
        protocol: PROTOCOL,
        recovery,
        protect_replay: protect_replay && evidence.is_some(),
        history_version,
        macos_history: cfg!(target_os = "macos") && history_version == HISTORY_VERSION,
        conversation_reports: true,
    };
    crate::descriptor_frame::send_json_with_fds_until(
        &holder.control,
        &request,
        &[],
        deadline,
        MAX_FRAME as usize,
        3,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .map_err(|error| failed(io::Error::other(error)))?;
    let attached = crate::descriptor_frame::receive_json_with_fds_until::<Report>(
        &holder.control,
        deadline,
        MAX_FRAME as usize,
        MAX_DESCRIPTORS,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .map_err(|error| failed(io::Error::other(error)))?;
    let (report, mut descriptors) = attached;
    let Report::Attached {
        protocol,
        pid,
        exited,
        screen,
        output,
        screen_lost,
        replay_history,
        launch_directory,
        root_started,
        adopts_orphans,
        report_token,
        exited_survivors,
        failed_start,
    } = report
    else {
        return Err(format!(
            "terminal holder at {} answered out of turn",
            socket.display()
        ));
    };
    if !ADOPTABLE.contains(&protocol) {
        return Err(format!(
            "terminal holder at {} speaks protocol {protocol}, which this daemon cannot adopt",
            socket.display()
        ));
    }
    if require_registered && protocol < PARKABLE {
        return Err("The registered terminal holder cannot park replay".into());
    }
    if evidence
        .as_ref()
        .is_some_and(|record| record.root.pid != pid)
    {
        return Err("holder root process no longer matches discovery evidence".into());
    }
    let mut exited = exited;
    let mut exited_survivors = exited_survivors;
    if exited.is_none()
        && evidence
            .as_ref()
            .is_some_and(|record| !record.root.is_current())
    {
        let exit_deadline = (Instant::now() + Duration::from_millis(500)).min(deadline);
        if let Some((wait_status, survivors)) =
            await_mid_attach_exit(&holder.control, exit_deadline)
        {
            exited = Some(wait_status);
            exited_survivors = survivors;
        } else {
            return Err("holder root process no longer matches discovery evidence".into());
        }
    }
    let conversation_reports = offered_reports(report_token, &mut descriptors)?;
    let history = if protocol == PROTOCOL && history_version == HISTORY_VERSION {
        match offered_history(&mut descriptors) {
            Ok(history) => history,
            Err(error) => {
                tracing::warn!(%error, "terminal history could not be mapped on adoption");
                drop(holder);
                let Request::Attach { recovery, .. } = request else {
                    unreachable!();
                };
                return attach_with_replay_protection(
                    socket,
                    exits,
                    recovery,
                    protect_replay,
                    require_registered,
                    0,
                );
            }
        }
    } else {
        None
    };
    let decode = |encoded: String| {
        STANDARD
            .decode(encoded)
            .map_err(|error| format!("decode held terminal: {error}"))
    };
    let (screen, output) = (decode(screen)?, decode(output)?);
    let freeze_scope = evidence.as_ref().and_then(|record| {
        socket.parent().map(|directory| {
            super::close_processes::FreezeScope::from_record(directory.to_path_buf(), record)
        })
    });
    holder.protocol = protocol;
    holder.adoption_pending = evidence.is_some();
    holder.replay_protected = protect_replay && evidence.is_some();
    holder.registered = evidence.is_some();
    holder.directory = evidence
        .as_ref()
        .and_then(|_| socket.parent())
        .map(Path::to_owned);
    holder.record = evidence;
    holder.original_role = original_role;
    holder.screen_lost = screen_lost;
    // No release/kill authority is acquired until descriptor provenance and
    // every fallible watch resource have been installed. Anonymous holders do
    // not have adoption_pending to protect a refused handoff in Drop.
    let mut held = watched(
        holder,
        pid,
        root_started,
        descriptors,
        exited,
        exited_survivors,
        failed_start,
        exits,
        launch_directory,
        adopts_orphans,
        history,
        conversation_reports,
        freeze_scope,
    )?;
    held.holder.detached = false;
    let parkable = held.holder.registered && protocol >= PARKABLE;
    let adopted = Adopted {
        held,
        screen,
        output,
        screen_lost,
        replay_history,
    };
    Ok(if parkable {
        Attachment::Parked(ParkedAdoption(adopted))
    } else {
        Attachment::Legacy(adopted)
    })
}

/// Starts watching a holder that just handed over its terminal.
#[allow(clippy::too_many_arguments)]
fn watched(
    mut holder: Holder,
    pid: libc::pid_t,
    root_started: Option<u64>,
    descriptors: Vec<OwnedFd>,
    exited: Option<libc::c_int>,
    exited_survivors: Vec<ExitedSurvivor>,
    failed_start: bool,
    exits: Sender<ChildExit>,
    launch_directory: Option<crate::agent_execution::DirectoryIdentity>,
    adopts_orphans: bool,
    history: Option<Arc<History>>,
    conversation_reports: Option<(Token, OwnedFd)>,
    freeze_scope: Option<super::close_processes::FreezeScope>,
) -> Result<Held, String> {
    let (master, root, launch_directory) = decode_held_descriptors(
        holder.protocol,
        pid,
        root_started,
        launch_directory,
        descriptors,
    )?;
    let survivors = pin_exited_survivors(&exited_survivors);
    let pinned_family = Arc::new(std::sync::Mutex::new(Vec::new()));
    if let Some(wait_status) = exited {
        let _ = exits.try_send(Ok(Some(exit_status(wait_status))));
    }
    let (acknowledge, acknowledged) = crossbeam_channel::bounded(1);
    holder.acknowledged = Some(acknowledged);
    let reader = holder
        .control
        .try_clone()
        .map_err(|error| format!("watch terminal holder: {error}"))?;
    let (released, release) =
        std::io::pipe().map_err(|error| format!("watch terminal release: {error}"))?;
    let watch = Watch::start(
        reader,
        &root,
        holder
            .pin
            .as_ref()
            .ok_or("original terminal holder pin unavailable")?
            .process(),
        released,
        exits,
        acknowledge,
        Arc::clone(&pinned_family),
        exited.is_some(),
    )?;
    holder.release = Some(release);
    holder.watch = Some(watch);
    // Only a holder that adopts its terminal's orphans bounds the family by
    // its process tree; any other keeps the host-wide census.
    #[cfg(target_os = "linux")]
    let reaper = match holder.pin.as_ref().filter(|_| adopts_orphans) {
        Some(pin) => pin
            .process()
            .try_clone()
            .and_then(super::close_processes::FamilyReaper::new)
            .map_err(
                |error| tracing::warn!(%error, "terminal holder's process tree is unavailable"),
            )
            .ok(),
        None => None,
    };
    #[cfg(target_os = "macos")]
    let reaper = {
        let _ = adopts_orphans;
        None
    };
    let child = HeldChild {
        pid,
        pin: root,
        reaper,
        freeze_scope,
        pinned_family,
        awaited_jobs: std::sync::Mutex::new(Vec::new()),
    };
    if failed_start {
        child.record_awaited_jobs(survivors);
    } else {
        child.record_pinned_family(survivors);
    }
    Ok(Held {
        master: PtyMaster(master),
        child,
        holder,
        launch_directory,
        history,
        conversation_reports,
    })
}

fn offered_history(descriptors: &mut Vec<OwnedFd>) -> io::Result<Option<Arc<History>>> {
    // The optional report socket has already been removed. Crash history
    // follows the PTY master, any Linux root pidfd, and the launch directory.
    let expected = 1 + usize::from(cfg!(target_os = "linux")) + 1 + 1;
    if cfg!(any(target_os = "linux", target_os = "macos")) && descriptors.len() == expected {
        let fd = descriptors.pop().expect("counted history descriptor");
        return History::open(fd).map(Arc::new).map(Some);
    }
    Ok(None)
}

fn offered_reports(
    token: Option<Token>,
    descriptors: &mut Vec<OwnedFd>,
) -> Result<Option<(Token, OwnedFd)>, String> {
    token
        .map(|token| {
            descriptors
                .pop()
                .map(|socket| (token, socket))
                .ok_or_else(|| "terminal holder did not send its conversation report socket".into())
        })
        .transpose()
}

fn decode_held_descriptors(
    protocol: u32,
    pid: libc::pid_t,
    root_started: Option<u64>,
    identity: Option<crate::agent_execution::DirectoryIdentity>,
    descriptors: Vec<OwnedFd>,
) -> Result<(OwnedFd, PinnedProcess, Option<LaunchDirectoryPin>), String> {
    if !ADOPTABLE.contains(&protocol) {
        return Err("unsupported terminal launch-directory protocol".into());
    }
    // The master, the root's pin, and from protocol 5 the launch directory.
    let expected = 1 + usize::from(cfg!(target_os = "linux")) + usize::from(protocol >= 5);
    if descriptors.len() != expected {
        return Err(if protocol >= 5 {
            "terminal holder sent the wrong launch-directory descriptors".into()
        } else {
            "legacy terminal holder sent the wrong descriptors".into()
        });
    }
    let mut descriptors = descriptors.into_iter();
    let master = descriptors.next().expect("counted above");
    let root = RootPin::receive(pid, root_started, &mut descriptors)?;
    if protocol >= 5 {
        let directory = descriptors.next().expect("counted above");
        let identity = identity.ok_or("terminal holder did not attest its launch directory")?;
        let pin = checked_launch_directory(identity, Arc::new(File::from(directory)))?;
        Ok((master, root, Some(pin)))
    } else {
        if identity.is_some() {
            return Err("legacy holder cannot attest a launch directory".into());
        }
        Ok((master, root, None))
    }
}

fn exit_status(wait_status: libc::c_int) -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    ExitStatus::from(std::process::ExitStatus::from_raw(wait_status))
}

/// Spawn-time credit and original wait authority must never be separated by a
/// fallible ownership transfer. Adopted holders do not have this authority.
struct OriginalChild {
    child: Child,
    reservation: crate::daemon::child_reaper::Reservation,
}

fn spawn_original(
    command: &mut Command,
    reservation: crate::daemon::child_reaper::Reservation,
) -> io::Result<OriginalChild> {
    Ok(OriginalChild {
        child: command.spawn()?,
        reservation,
    })
}

impl OriginalChild {
    fn retain(self, pin: Option<PinnedChild>, reason: &str) {
        self.retain_with_recovery(pin, reason, false);
    }

    fn retain_with_recovery(self, pin: Option<PinnedChild>, reason: &str, recoverable: bool) {
        let Self { child, reservation } = self;
        reservation.quarantine();
        let Some(pin) = pin else {
            reservation.preserve_suspended(child, None, reason);
            return;
        };
        let retained = if recoverable {
            reservation.retain_recoverable(child, pin)
        } else {
            reservation.retain(child, pin)
        };
        if let Err((error, child, pin, reservation)) = retained {
            // retain returns every original operand intact on validation,
            // wakeup or service failure. No second reaper or PID lookup.
            reservation.preserve_suspended(child, Some(pin), &format!("{reason}: {error}"));
        }
    }
}

/// The holder's own pin: a child's for a holder this daemon started, which
/// its reaper can take over, or a process's for one it adopted.
enum HolderPin {
    Child(PinnedChild),
    Adopted(PinnedProcess),
}

impl HolderPin {
    fn process(&self) -> &PinnedProcess {
        match self {
            Self::Child(pin) => pin.process(),
            Self::Adopted(pin) => pin,
        }
    }
}

/// Local acknowledgement identity. The wire reports stay distinct all the way
/// to the operation waiting for them; an earlier operation may have timed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acknowledgement {
    ScreenCached,
    AdoptionCommitted,
    Detached,
}

fn await_acknowledgement(
    answers: &Receiver<Result<Acknowledgement, String>>,
    expected: Acknowledgement,
    deadline: Instant,
) -> Result<(), String> {
    loop {
        if Instant::now() >= deadline {
            return Err("terminal holder acknowledgement deadline elapsed".into());
        }
        let observed = answers
            .recv_deadline(deadline)
            .map_err(|error| error.to_string())??;
        if observed == expected {
            return Ok(());
        }
        // A late success for a different request cannot transfer custody.
        // Keep the original deadline rather than granting another full wait.
        tracing::warn!(
            ?expected,
            ?observed,
            "ignored a different terminal holder acknowledgement"
        );
    }
}

/// The daemon's end of a holder: its control socket and its process.
/// Dropping it releases the holder, unless the holder was detached.
pub(super) struct Holder {
    control: UnixStream,
    /// A holder this daemon started is its child, which it reaps. An adopted
    /// holder's parent is whoever inherited it from the daemon that started it.
    process: Option<OriginalChild>,
    pin: Option<HolderPin>,
    protocol: u32,
    watch: Option<Watch>,
    /// Dropping this ends a watch still waiting on a root its holder left.
    release: Option<std::io::PipeWriter>,
    /// The holder's typed answers, relayed by the original control watch.
    acknowledged: Option<Receiver<Result<Acknowledgement, String>>>,
    detached: bool,
    recoverable_shutdown: bool,
    awaiting_grant: bool,
    fresh_start_pending: bool,
    adoption_pending: bool,
    replay_protected: bool,
    registered: bool,
    screen_lost: bool,
    cleanup_proved: bool,
    record: Option<Record>,
    /// Where `record` is registered.
    directory: Option<PathBuf>,
    original_role: Option<crate::daemon::holder_registry::OriginalRole>,
}

impl Holder {
    /// The already-authenticated original holder, never a new PID lookup.
    pub(super) fn original_process_descriptor(&self) -> io::Result<Option<PinnedProcess>> {
        self.pin
            .as_ref()
            .map(|pin| pin.process().try_clone())
            .transpose()
    }

    /// The child pin for the reaper, which only a holder this daemon started
    /// has.
    fn take_child_pin(&mut self) -> Option<PinnedChild> {
        match self.pin.take()? {
            HolderPin::Child(pin) => Some(pin),
            adopted @ HolderPin::Adopted(_) => {
                self.pin = Some(adopted);
                None
            }
        }
    }

    pub(super) fn original_role(&self) -> Option<&crate::daemon::holder_registry::OriginalRole> {
        self.original_role.as_ref()
    }
    pub(super) fn record(&self) -> Option<&Record> {
        self.record.as_ref()
    }
    /// What was typed into the terminal, recorded for as long as its record
    /// lets a later daemon find it.
    pub(super) fn typed(&self, execution: uuid::Uuid) -> Option<Arc<super::typed::Ledger>> {
        let (record, directory) = (self.record.as_ref()?, self.directory.as_ref()?);
        Some(super::typed::Ledger::open(
            &registry::typed(directory, record.terminal),
            record.execution(),
            execution,
        ))
    }
    pub(super) fn prove_cleanup(&mut self) {
        self.cleanup_proved = true;
    }

    fn cancel_preparation(&mut self) {
        // With no grant, closing control cancels the parked root. Let a
        // responsive holder clean up its private files before sending SIGKILL.
        self.leave_for_successor();
        let Some(mut process) = self.process.take() else {
            return;
        };
        let wait = |child: &mut Child| {
            if let Some(pin) = &self.pin {
                let _ = pin.process().wait_for_exit(RELEASE_GRACE);
            }
            matches!(child.try_wait(), Ok(Some(_)))
        };
        if wait(&mut process.child) {
            return;
        }
        let _ = process.child.kill();
        if wait(&mut process.child) {
            return;
        }
        let pid = process.child.id();
        tracing::warn!(
            pid,
            "cancelled unpublished terminal holder is still unreaped after the release grace period"
        );
        let Some(pin) = self.take_child_pin() else {
            reap_cancelled_holder(process.child, process.reservation);
            return;
        };
        if let Err((error, child, _, reservation)) = process
            .reservation
            .retain_cancelled_before_grant(process.child, pin)
        {
            tracing::warn!(pid, %error, "could not transfer the cancelled holder's pending wait");
            reap_cancelled_holder(child, reservation);
        }
    }

    pub(super) fn finish_fresh_start(&mut self) {
        self.fresh_start_pending = false;
    }

    pub(super) fn abort_fresh_start(
        &mut self,
        child: &HeldChild,
        identity: Option<&super::RootIdentity>,
        budget: super::ShutdownBudget,
    ) {
        let deadline = Instant::now() + budget.deadline;
        let stop_family = || -> Result<(), String> {
            let mut family = super::FrozenFamily::capture(
                identity.ok_or("Terminal root identity unavailable")?,
                deadline,
            )?;
            family.kill(deadline)?;
            if !family.wait_until(deadline)? {
                return Err("Terminal process cleanup remains unconfirmed".into());
            }
            Ok(())
        };
        let stopped = stop_family();
        // Capture is best effort. It can race the exact root's reap, and
        // an empty session cannot prove its detached jobs are gone.
        if let Err(error) = stopped
            && !matches!(child.pin.reaped(), Ok(true))
        {
            tracing::debug!(%error, "could not stop the failed terminal startup family");
        }
        // The holder releases only once everything it reported or tracks is
        // gone. Otherwise the request tells it that this start failed: a
        // registered one says so to its successor, and an unregistered one,
        // which can have none, waits instead of exiting on control EOF.
        match self.release_failed_start() {
            Ok(()) => self.finish_fresh_start(),
            Err(error) => {
                tracing::warn!(
                    %error,
                    registered = self.registered,
                    "terminal startup cleanup remains unconfirmed"
                );
                if self.registered {
                    self.leave_after_unconfirmed_shutdown();
                } else {
                    self.leave_for_successor();
                }
            }
        }
    }

    fn release_failed_start(&self) -> Result<(), String> {
        // The holder is the sole waiter for the root and owns its descendant
        // tracking (subreaper on Linux; kqueue + custody marker on macOS).
        let deadline = Instant::now() + RELEASE_GRACE;
        crate::descriptor_frame::send_json_with_fds_until(
            &self.control,
            &Request::ReleaseFailedStart,
            &[],
            deadline,
            MAX_FRAME as usize,
            0,
            crate::descriptor_frame::FrameByteOrder::LittleEndian,
        )
        .map_err(|error| format!("request failed-start release: {error}"))?;
        if self
            .pin
            .as_ref()
            .is_some_and(|pin| pin.process().wait_for_exit_until(deadline).unwrap_or(false))
        {
            return Ok(());
        }
        Err("Terminal holder did not confirm failed-start release".into())
    }

    /// Only a checked close of the exact original family authorizes discarding
    /// an unconfirmed startup replay. It supersedes provisional adoption; an
    /// ordinary Drop, failed inspection or timeout never calls this method.
    pub(super) fn prove_startup_cleanup(&mut self) {
        self.cleanup_proved = true;
        self.adoption_pending = false;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_after_actual_commit_for_test(&mut self) -> Result<(), String> {
        self.commit_adoption()?; // real original holder acknowledged and cleared replay
        // Inject the caller's uncertain outcome at precisely that irreversible
        // boundary, retaining the conservative phase of a lost acknowledgement.
        self.adoption_pending = true;
        Err("injected local failure AFTER actual holder commit acknowledgement".into())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn startup_cleanup_state_for_test(&self) -> (bool, bool) {
        (self.adoption_pending, self.cleanup_proved)
    }
    pub(super) fn registered(&self) -> bool {
        self.registered
    }

    pub(super) fn leave_for_successor(&mut self) {
        self.detached = true;
        let _ = self.control.shutdown(std::net::Shutdown::Both);
    }

    pub(super) fn leave_after_unconfirmed_shutdown(&mut self) {
        debug_assert!(self.registered);
        self.recoverable_shutdown = true;
        self.leave_for_successor();
    }

    pub(super) fn cache_screen(&mut self, screen: &[u8]) -> Result<(), String> {
        if !self.registered || screen.len() > MAX_SCREEN {
            return Err("completed holder screen is not retainable".into());
        }
        self.control
            .set_write_timeout(Some(HANDOVER_TIMEOUT))
            .and_then(|()| {
                send(
                    &self.control,
                    &Request::CacheScreen {
                        screen: STANDARD.encode(screen),
                        screen_lost: self.screen_lost,
                    },
                    &[],
                )
            })
            .and_then(|()| self.control.set_write_timeout(None))
            .map_err(|error| error.to_string())?;
        await_acknowledgement(
            self.acknowledged
                .as_ref()
                .ok_or("holder acknowledgement unavailable")?,
            Acknowledgement::ScreenCached,
            Instant::now() + HANDOVER_TIMEOUT,
        )
    }
    pub(super) fn adoption_pending(&self) -> bool {
        self.adoption_pending
    }
    pub(super) fn commit_adoption(&mut self) -> Result<(), String> {
        if !self.adoption_pending {
            return Ok(());
        }
        self.control
            .set_write_timeout(Some(HANDOVER_TIMEOUT))
            .and_then(|()| send(&self.control, &Request::CommitAdoption, &[]))
            .and_then(|()| self.control.set_write_timeout(None))
            .map_err(|error| error.to_string())?;
        await_acknowledgement(
            self.acknowledged
                .as_ref()
                .ok_or("holder acknowledgement unavailable")?,
            Acknowledgement::AdoptionCommitted,
            Instant::now() + HANDOVER_TIMEOUT,
        )?;
        self.adoption_pending = false;
        Ok(())
    }

    pub(super) fn clear_retained_replay(&mut self) {
        if !self.replay_protected || self.adoption_pending || self.detached {
            return;
        }
        self.replay_protected = false;
        let sent = self
            .control
            .set_write_timeout(Some(HANDOVER_TIMEOUT))
            .and_then(|()| send(&self.control, &Request::CommitAdoption, &[]))
            .and_then(|()| self.control.set_write_timeout(None));
        if sent.is_err() {
            return;
        }
        if let Some(acknowledged) = self.acknowledged.as_ref() {
            let _ = await_acknowledgement(
                acknowledged,
                Acknowledgement::AdoptionCommitted,
                Instant::now() + HANDOVER_TIMEOUT,
            );
        }
    }

    fn new(control: UnixStream, process: Option<OriginalChild>) -> Self {
        Self {
            control,
            awaiting_grant: process.is_some(),
            process,
            pin: None,
            protocol: 0,
            watch: None,
            release: None,
            acknowledged: None,
            detached: false,
            recoverable_shutdown: false,
            fresh_start_pending: false,
            adoption_pending: false,
            replay_protected: false,
            registered: false,
            screen_lost: false,
            cleanup_proved: false,
            record: None,
            directory: None,
            original_role: None,
        }
    }

    /// Leaves the terminal running under its holder, which listens on
    /// `socket` for a successor to [`adopt`] it, with `screen` and the
    /// terminal's output meanwhile. Nothing may read the terminal here once
    /// this succeeds: the holder reads it now, and dropping this leaves it be.
    /// On failure the holder is still attached.
    pub(super) fn detach(
        &mut self,
        socket: &Path,
        screen: &[u8],
        parser_size: Option<TerminalSize>,
    ) -> Result<(), String> {
        if !ADOPTABLE.contains(&self.protocol) {
            return Err(format!(
                "terminal holder speaks protocol {}, which cannot be detached",
                self.protocol
            ));
        }
        if screen.len() > MAX_SCREEN {
            return Err("terminal screen is too large to detach".to_owned());
        }
        // A socket left by an earlier attempt would refuse the holder's bind.
        match if self.protocol < 3 {
            std::fs::remove_file(socket)
        } else {
            Ok(())
        } {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(format!("clear {}: {error}", socket.display()));
            }
            _ => {}
        }
        let request = Request::Detach {
            socket: socket.to_owned(),
            screen: STANDARD.encode(screen),
            parser_size,
        };
        // A holder that stopped reading must not hold its daemon's shutdown.
        self.control
            .set_write_timeout(Some(HANDOVER_TIMEOUT))
            .and_then(|()| send(&self.control, &request, &[]))
            .and_then(|()| self.control.set_write_timeout(None))
            .map_err(|error| format!("detach terminal holder: {error}"))?;
        await_acknowledgement(
            self.acknowledged
                .as_ref()
                .ok_or("holder acknowledgement unavailable")?,
            Acknowledgement::Detached,
            Instant::now() + HANDOVER_TIMEOUT,
        )?;
        self.detached = true;
        Ok(())
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        if self.awaiting_grant {
            self.cancel_preparation();
            return;
        }
        if self.fresh_start_pending && !self.detached {
            self.leave_after_unconfirmed_shutdown();
        } else if self.adoption_pending {
            // A failed emulator/reader setup must leave the original process
            // adoptable. It never acquired authority to close that session.
            self.detached = true;
            let _ = self.control.shutdown(std::net::Shutdown::Both);
        }
        if !self.detached {
            // First, so the watch takes the holder's exit for the release it is.
            drop(self.release.take());
            let request = if self.cleanup_proved && self.protocol >= 4 {
                Request::ReleaseProved
            } else {
                Request::Release
            };
            let _ = send(&self.control, &request, &[]);
            let exited = self
                .pin
                .as_ref()
                .is_some_and(|pin| pin.process().wait_for_exit(RELEASE_GRACE).unwrap_or(false));
            if !exited && self.cleanup_proved && self.protocol >= 4 {
                // A proved release may still be fsyncing its receipt. Keep
                // that exact owner alive; killing it would erase the only
                // authority for a retry after the daemon exits.
                if let Some(process) = self.process.take() {
                    process.retain(
                        self.take_child_pin(),
                        "Terminal receipt release remains pending",
                    );
                }
            } else if !exited {
                tracing::warn!("killing a terminal holder that did not exit when released");
                match (&mut self.process, &self.pin) {
                    (Some(process), _) => {
                        let _ = process.child.kill();
                    }
                    (None, Some(pin)) => {
                        let _ = pin.process().signal(libc::SIGKILL);
                    }
                    (None, None) => {}
                }
            }
            if let Some(mut process) = self.process.take()
                && let Err(error) = process.child.wait()
            {
                process.retain(
                    self.take_child_pin(),
                    &format!("Terminal child wait failed: {error}"),
                );
            }
            // Successful exact wait drops its reservation normally.
        } else if let Some(process) = self.process.take() {
            process.retain_with_recovery(
                self.take_child_pin(),
                "Detached terminal child custody transfer",
                self.recoverable_shutdown,
            );
        }
        // Ending a watch does not end original child custody. A detached
        // original is now owned by the bounded exact-child reaper.
        drop(self.release.take());
        if let Some(watch) = self.watch.take() {
            watch.stop();
        }
    }
}

/// A holder's PTY master, shared with the holder that opened it.
pub(super) struct PtyMaster(OwnedFd);

impl PtyMaster {
    /// Ask the kernel to notify this PTY's foreground group. A numeric
    /// tcgetpgrp/kill pair could instead signal a reused process-group ID.
    pub(super) fn request_redraw(&self) -> io::Result<()> {
        let mut original: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: the owned PTY and writable winsize outlive both ioctls.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCGWINSZ, &mut original) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let mut changed = original;
        changed.ws_xpixel ^= 1;
        // Pixel-only change keeps text rows/columns stable while forcing
        // SIGWINCH; restore the exact original size before returning.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ, &changed) } == -1 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ, &original) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn resize(&self, size: PtySize) -> io::Result<()> {
        let size = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.pixel_width,
            ws_ypixel: size.pixel_height,
        };
        // SAFETY: the descriptor is owned and `size` outlives the call.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), libc::TIOCSWINSZ, &size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A further descriptor for the same master, closed on exec.
    pub(super) fn duplicate(&self) -> io::Result<OwnedFd> {
        self.0.try_clone()
    }
}

impl AsRawFd for PtyMaster {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// The root process of a held terminal. Its holder is the parent that reaps
/// it; the daemon signals it through a pin, which can never reach a process
/// that reused the pid.
pub(super) struct HeldChild {
    pid: libc::pid_t,
    pin: PinnedProcess,
    /// The holder, when the terminal's family is confined to its tree.
    reaper: Option<super::close_processes::FamilyReaper>,
    /// Registry scope for close-time crash recovery journals.
    freeze_scope: Option<super::close_processes::FreezeScope>,
    /// Family members pinned while the root was still unreaped (live
    /// observation on Linux/macOS plus pre-reap holder capture on macOS). They
    /// give a close authority over what it finds left. They don't make the
    /// terminal wait: one still in the root's session is counted there, and
    /// one that left it, such as a daemon started here, outlives the terminal.
    pinned_family: Arc<std::sync::Mutex<Vec<super::close_processes::PinnedMember>>>,
    /// What a confirmed close set out to stop, and what a failed start left.
    /// The terminal's cleanup waits for these whatever session they are in.
    awaited_jobs: std::sync::Mutex<Vec<super::close_processes::PinnedMember>>,
}

impl HeldChild {
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    pub(super) fn reaper(&self) -> Option<&super::close_processes::FamilyReaper> {
        self.reaper.as_ref()
    }

    pub(super) fn freeze_scope(&self) -> Option<&super::close_processes::FreezeScope> {
        self.freeze_scope.as_ref()
    }

    #[cfg(test)]
    pub(super) fn from_pin_for_test(pid: libc::pid_t, pin: PinnedProcess) -> Self {
        Self {
            pid,
            pin,
            reaper: None,
            freeze_scope: None,
            pinned_family: Arc::new(std::sync::Mutex::new(Vec::new())),
            awaited_jobs: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(super) fn record_pinned_family(&self, members: Vec<super::close_processes::PinnedMember>) {
        record_pinned_into(&self.pinned_family, members);
    }

    /// Pins jobs the cleanup has to wait for even outside the root's session:
    /// what a confirmed close set out to stop, and what a failed start left.
    pub(super) fn record_awaited_jobs(&self, members: Vec<super::close_processes::PinnedMember>) {
        let pins = members
            .iter()
            .filter_map(|member| member.try_clone().ok())
            .collect();
        record_pinned_into(&self.pinned_family, pins);
        record_pinned_into(&self.awaited_jobs, members);
    }

    /// Whether a job from [`Self::record_awaited_jobs`] still runs.
    pub(super) fn awaits_jobs(&self) -> bool {
        self.awaited_jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(super::close_processes::PinnedMember::is_live)
    }

    pub(super) fn prune_exited_pins(&self) {
        let mut pinned = self
            .pinned_family
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pinned.retain(super::close_processes::PinnedMember::is_live);
    }

    pub(super) fn has_live_pin_in_group(&self, group: libc::pid_t) -> bool {
        let pinned = self
            .pinned_family
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pinned
            .iter()
            .any(|member| member.group == group && member.is_live())
    }

    pub(super) fn pinned_family_full(&self) -> bool {
        let pinned = self
            .pinned_family
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pinned.len() >= super::close_processes::MAX_PINNED_FAMILY
    }

    /// Reconstructs an exited `RootIdentity` for a root that was already reaped
    /// before adoption, using the holder's pin and reaper/start time.
    pub(super) fn exited_root_identity(&self) -> Option<super::close_processes::RootIdentity> {
        let pidfd = self.duplicate_pin().ok()?;
        #[cfg(target_os = "macos")]
        let start = self.pin.started_ticks();
        #[cfg(target_os = "linux")]
        let start = self.reaper.as_ref().map_or(0, |reaper| reaper.start());
        Some(super::close_processes::RootIdentity::from_exited_child(
            self.pid,
            start,
            pidfd,
            self.reaper.as_ref(),
            self.freeze_scope.clone(),
        ))
    }

    pub(super) fn pinned_family_snapshot(&self) -> Vec<super::close_processes::PinnedMember> {
        let mut pinned = self
            .pinned_family
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pinned.retain(super::close_processes::PinnedMember::is_live);
        pinned
            .iter()
            .filter_map(|member| member.try_clone().ok())
            .collect()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn foreground_group(&self, master: &PtyMaster) -> Option<libc::pid_t> {
        use std::os::unix::ffi::OsStrExt;

        // Darwin restricts TIOCGPGRP to the process's own controlling tty.
        // Read the held root's controlling tty instead and match it to the
        // slave device of this live master, without opening that slave.
        let mut name = [0u8; 128];
        // SAFETY: TIOCPTYGNAME on a master writes at most 128 bytes.
        if unsafe {
            libc::ioctl(
                master.as_raw_fd(),
                libc::TIOCPTYGNAME.into(),
                name.as_mut_ptr(),
            )
        } != 0
        {
            return None;
        }
        let name = std::ffi::CStr::from_bytes_until_nul(&name).ok()?;
        let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
        let slave = path.symlink_metadata().ok()?;
        if !slave.file_type().is_char_device() {
            return None;
        }
        self.pin.terminal_foreground_group(slave.rdev())
    }

    /// Another pin of this exact root.
    pub(super) fn duplicate_pin(&self) -> io::Result<PinnedProcess> {
        self.pin.try_clone()
    }

    /// Whether the root has not been reaped yet. Anything read about its pid
    /// before this answers true was read about the root itself.
    pub(super) fn unreaped(&self) -> bool {
        matches!(self.pin.reaped(), Ok(false))
    }

    /// Hangs the root up, as closing its terminal would. A root that already
    /// exited counts as hung up; one that ignores the hangup keeps running.
    pub(super) fn kill(&self) -> io::Result<()> {
        self.pin.signal(libc::SIGHUP).map(drop)
    }

    pub(super) fn exited_within(&self, grace: Duration) -> io::Result<bool> {
        self.pin.wait_for_exit(grace)
    }

    /// Escalates only this pinned root after a graceful hangup was ignored.
    /// The pin cannot acquire authority over a reused numeric process ID.
    pub(super) fn force_kill(&self) -> io::Result<()> {
        self.pin.signal(libc::SIGKILL).map(drop)
    }
}

fn record_pinned_into(
    target: &std::sync::Mutex<Vec<super::close_processes::PinnedMember>>,
    incoming: Vec<super::close_processes::PinnedMember>,
) {
    if incoming.is_empty() {
        return;
    }
    let mut pinned = target.lock().unwrap_or_else(|error| error.into_inner());
    pinned.retain(super::close_processes::PinnedMember::is_live);
    for member in incoming {
        if !member.is_live() {
            continue;
        }
        if pinned
            .iter()
            .any(|existing| existing.pid == member.pid && existing.start == member.start)
        {
            continue;
        }
        if pinned.len() >= super::close_processes::MAX_PINNED_FAMILY {
            break;
        }
        pinned.push(member);
    }
}

#[cfg(target_os = "macos")]
fn pin_exited_survivors(survivors: &[ExitedSurvivor]) -> Vec<super::close_processes::PinnedMember> {
    let mut pinned = Vec::new();
    for survivor in survivors {
        let Ok(pid) = u32::try_from(survivor.pid) else {
            continue;
        };
        if let Ok(pidfd) = PinnedProcess::open_live_started(pid, survivor.start) {
            pinned.push(super::close_processes::PinnedMember {
                pid: survivor.pid,
                group: survivor.group,
                start: survivor.start,
                pidfd,
            });
            if pinned.len() >= super::close_processes::MAX_PINNED_FAMILY {
                break;
            }
        }
    }
    pinned
}

#[cfg(not(target_os = "macos"))]
fn pin_exited_survivors(
    _survivors: &[ExitedSurvivor],
) -> Vec<super::close_processes::PinnedMember> {
    Vec::new()
}

/// Serves as a holder when this image was executed as one.
///
/// It runs as an initializer (`.init_array`, Mach-O's `__mod_init_func`),
/// before `main`, so every image that can start a
/// holder can also be one: the daemon, and any test harness that links the
/// terminal host. None of them needs a hook in its own `main`, and a holder
/// never initializes anything it does not use. Any other invocation costs one
/// read of its own command line.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_os = "macos",
    unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")
)]
static SERVE: extern "C" fn() = serve_if_requested;

extern "C" fn serve_if_requested() {
    let Some(command_line) = crate::process::command_line() else {
        return;
    };
    let mut arguments = command_line.iter().map(Vec::as_slice).skip(1);
    let role = arguments.next();
    if role != Some(ARGUMENT.as_bytes()) && role != Some(launch::ARGUMENT.as_bytes()) {
        return;
    }
    let control = arguments
        .next()
        .and_then(|fd| std::str::from_utf8(fd).ok()?.parse::<RawFd>().ok())
        .filter(|&fd| fd > libc::STDERR_FILENO);
    if role == Some(launch::ARGUMENT.as_bytes()) {
        match control {
            Some(fd) => launch::exec_if_requested(fd),
            None => std::process::exit(2),
        }
    }
    std::process::exit(match control {
        // SAFETY: the daemon passed exactly this descriptor, and nothing else
        // in this process has claimed it this early.
        Some(fd) => serve(unsafe { UnixStream::from_raw_fd(fd) }),
        None => 2,
    });
}

#[derive(Debug, Serialize, Deserialize)]
struct PublishedResidence {
    directory: std::ffi::OsString,
    record: Record,
    socket_device: u64,
    socket_inode: u64,
}

struct Residence {
    directory: PathBuf,
    listener: UnixListener,
    record: Record,
    socket_device: u64,
    socket_inode: u64,
    retire_on_drop: bool,
}

impl Residence {
    fn create(
        directory: PathBuf,
        terminal: crate::model::TerminalId,
        holder: registry::Process,
        pid: libc::pid_t,
    ) -> Result<Self, String> {
        let boot = crate::daemon::read_boot_id().map_err(|error| error.to_string())?;
        crate::secure_file::prepare_private_directory(&directory)
            .map_err(|error| error.to_string())?;
        let record = Record {
            version: PROTOCOL,
            build: Some(crate::daemon::holder_registry::BuildIdentity::current(
                crate::daemon::holder_registry::Kind::Terminal,
            )),
            kind: crate::daemon::holder_registry::Kind::Terminal,
            application: crate::instance::APPLICATION_ID.into(),
            boot,
            terminal,
            holder,
            root: registry::Process::read(pid).map_err(|error| error.to_string())?,
        };
        let socket = registry::socket(&directory, record.terminal);
        // Recovery can retire this ID if the daemon exits between the
        // registration steps. A bare socket has no such ownership evidence.
        if let Err(error) = record.create(&directory) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.to_string());
            }
            // A daemon can exit after writing the record and before the
            // holder receives it. Retry may retire that exact dead owner.
            let Some(previous) = registry::evidence(&socket)?
                .filter(|previous| previous.holder_gone() && previous.root.is_gone())
            else {
                return Err("A terminal holder already owns this endpoint".into());
            };
            previous.remove(&directory);
            record
                .create(&directory)
                .map_err(|error| error.to_string())?;
        }
        let prepared = crate::daemon::holder_registry::with_socket_address(&socket, |path| {
            use socket2::{Domain, SockAddr, Socket, Type};
            let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            socket.bind(&SockAddr::unix(path)?)?;
            Ok(OwnedFd::from(socket))
        });
        let listener = match prepared {
            Ok(socket) => UnixListener::from(socket),
            Err(error) => {
                let _ = record.remove_record(&directory);
                return Err(error.to_string());
            }
        };
        let metadata = match std::fs::symlink_metadata(&socket) {
            Ok(metadata) => metadata,
            Err(error) => {
                drop(listener);
                record.remove(&directory);
                return Err(error.to_string());
            }
        };
        Ok(Self {
            directory,
            listener,
            record,
            socket_device: metadata.dev(),
            socket_inode: metadata.ino(),
            retire_on_drop: true,
        })
    }

    fn publication(&self) -> PublishedResidence {
        PublishedResidence {
            directory: self.directory.clone().into_os_string(),
            record: self.record.clone(),
            socket_device: self.socket_device,
            socket_inode: self.socket_inode,
        }
    }

    fn retire(&self) -> io::Result<()> {
        let path = registry::socket(&self.directory, self.record.terminal);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.file_type().is_socket()
                    && metadata.dev() == self.socket_device
                    && metadata.ino() == self.socket_inode =>
            {
                match std::fs::remove_file(path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    result => result?,
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.record.remove_record(&self.directory)
    }
}

impl Drop for Residence {
    fn drop(&mut self) {
        if self.retire_on_drop {
            let _ = self.retire();
        }
    }
}

struct PtyRoot {
    pid: libc::pid_t,
    pin: PinnedChild,
    exit: Option<libc::c_int>,
    exited_survivors: Vec<ExitedSurvivor>,
    /// See [`Report::Attached`].
    failed_start: bool,
    private_tmp: Option<crate::daemon::codex_temp::PrivateDir>,
    temp_cleanup: Option<thread::JoinHandle<()>>,
    activity: Option<crate::account::login_activity::Activity>,
    /// The terminal's orphans, which this holder reaps.
    orphans: Option<Orphans>,
    conversation_reports: Option<Endpoint>,
}

impl PtyRoot {
    fn poll_fd(&self) -> RawFd {
        // A negative descriptor is skipped once the root is reaped.
        if self.exit.is_some() {
            -1
        } else {
            self.pin.exit_readiness().as_raw_fd()
        }
    }

    fn reap(&mut self) -> Option<libc::c_int> {
        // Capture surviving family members while the root is still an unreaped
        // child of this holder, before waitpid allows PID or session reuse.
        let survivors = self.orphans.as_mut().map_or_else(Vec::new, |orphans| {
            orphans.capture_pre_reap_survivors(self.pid)
        });
        let status = reap(self.pid)?;
        self.exit = Some(status);
        self.exited_survivors = survivors;
        if let Some(activity) = self.activity.take() {
            activity.reaped();
        }
        if let Some(private_tmp) = self.private_tmp.take() {
            self.temp_cleanup = private_tmp.reclaim_in_background();
        }
        // An exited root waiting to be reaped can hide exited orphans.
        self.reap_orphans();
        Some(status)
    }

    /// Readable when a child or tracked descendant event may be ready.
    fn orphans_fd(&self) -> RawFd {
        self.orphans.as_ref().map_or(-1, Orphans::readiness)
    }

    fn reap_orphans(&mut self) {
        let unreaped = self.exit.is_none().then_some(self.pid);
        if let Some(orphans) = &mut self.orphans {
            // Once reaped, the root's pid can name an adopted orphan.
            orphans.reap(unreaped);
        }
    }

    fn adopts_orphans(&self) -> bool {
        self.orphans.as_ref().is_some_and(Orphans::adopts_orphans)
    }

    fn failed_start_is_empty(&mut self) -> bool {
        if self.exit.is_none() {
            return false;
        }
        #[cfg(target_os = "macos")]
        if self.exited_survivors.iter().any(|survivor| {
            u32::try_from(survivor.pid)
                .ok()
                .and_then(|pid| crate::pinned_process::exited_since(pid, survivor.start).ok())
                != Some(true)
        }) {
            return false;
        }
        self.orphans
            .as_mut()
            .is_some_and(|orphans| orphans.reap_to_empty(self.pid))
    }

    fn wait_until_empty(&mut self) {
        #[cfg(target_os = "macos")]
        if self.exit.is_none() {
            let _ = self.reap();
        }
        if let Some(orphans) = &mut self.orphans {
            orphans.wait_until_empty(self.pid);
        }
        #[cfg(target_os = "macos")]
        {
            let mut wait = Duration::from_millis(20);
            while self.exited_survivors.iter().any(|survivor| {
                u32::try_from(survivor.pid)
                    .ok()
                    .and_then(|pid| crate::pinned_process::exited_since(pid, survivor.start).ok())
                    != Some(true)
            }) {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_millis(250));
            }
        }
    }
}

fn serve(control: UnixStream) -> i32 {
    // SAFETY: plain process attribute changes, made before anything else
    // runs. A write to a daemon that went away must fail rather than kill the
    // holder, the holder has no terminal whose hangup could concern it, and
    // the name is a static C string.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        // Reaping the root is this holder's job, which an inherited
        // SIGCHLD disposition of "ignore" would do behind its back.
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        libc::fcntl(control.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    crate::process::set_name(PROCESS_NAME);
    // Before any thread starts, so every thread leaves child exits to it.
    // Darwin has no subreaper, so a holder there adopts nothing to reap.
    let fail = |message: String| {
        let _ = send(&control, &Report::Failed(message), &[]);
        1
    };
    #[cfg(target_os = "linux")]
    let orphans = match Orphans::watch() {
        Ok(orphans) => Some(orphans),
        Err(error) => return fail(format!("watch for terminal holder child exits: {error}")),
    };
    let (
        command,
        size,
        mut recovery,
        isolate_codex_tmp,
        approved_directory,
        report_endpoint,
        mut descriptors,
    ) = match receive::<Request>(&control) {
        Ok(Some((
            Request::Spawn {
                command,
                size,
                recovery,
                isolate_codex_tmp,
                launch_directory,
                report_endpoint,
            },
            descriptors,
        ))) => (
            command,
            size,
            recovery,
            isolate_codex_tmp,
            launch_directory,
            report_endpoint,
            descriptors,
        ),
        _ => return 1,
    };
    let conversation_reports = match report_endpoint {
        Some(published) => match descriptors.pop() {
            Some(socket) => match Endpoint::from_published(published, socket) {
                Ok(endpoint) => Some(endpoint),
                Err(error) => return fail(format!("receive terminal report socket: {error}")),
            },
            None => return fail("Terminal report endpoint descriptor is missing".into()),
        },
        None => None,
    };
    if let Some(recovery) = &recovery {
        let authority = (|| {
            let boot = crate::daemon::read_boot_id()?;
            recovery
                .validate(&boot, recovery.source.id)
                .map_err(io::Error::other)?;
            let peer = peer_credentials(&control)?;
            if peer.uid != unsafe { libc::getuid() } {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            authorize_successor(
                peer.pid as libc::pid_t,
                &recovery
                    .source
                    .continuity
                    .live_proof()
                    .ok_or(io::ErrorKind::PermissionDenied)?,
            )
        })();
        if let Err(error) = authority {
            return fail(format!("authorize terminal holder: {error}"));
        }
    }
    let mut command = match STANDARD
        .decode(command)
        .map_err(|error| error.to_string())
        .and_then(|command| {
            postcard::from_bytes::<CommandBuilder>(&command).map_err(|error| error.to_string())
        }) {
        Ok(command) => command,
        Err(error) => return fail(format!("decode terminal command: {error}")),
    };
    let program = command
        .get_argv()
        .first()
        .map(|program| program.to_string_lossy().into_owned())
        .unwrap_or_default();
    let launch_directory = match (approved_directory, descriptors.len()) {
        (None, 0) => pin_launch_directory(&command),
        (Some(identity), 1) => checked_launch_directory(
            identity,
            Arc::new(File::from(
                descriptors.pop().expect("one launch directory descriptor"),
            )),
        ),
        _ => Err("Terminal launch directory identity and descriptor count disagree".into()),
    };
    let launch_directory = match launch_directory {
        Ok(pin) => pin,
        Err(error) => return fail(error),
    };
    if let Err(error) = crate::daemon::process_scope::enroll_hosted_holder() {
        return fail(format!("Cannot isolate hosted terminal: {error}"));
    }
    // Before the root starts, so all its descendants have this subreaper.
    #[cfg(target_os = "linux")]
    if let Err(error) = crate::process::become_subreaper() {
        return fail(format!("adopt terminal holder descendants: {error}"));
    }
    if let Err(error) = enter_launch_directory(&mut command, &launch_directory) {
        return fail(error);
    }
    // The holder survives daemon replacement, as does the directory it
    // owns. Resolve a relative TMPDIR from the pinned cwd just entered.
    let mut private_tmp = if isolate_codex_tmp {
        let cwd = command.get_cwd().map(Path::new);
        match crate::daemon::codex_temp::PrivateDir::create(command.get_env("TMPDIR"), cwd) {
            Ok(directory) => {
                for key in crate::daemon::codex_temp::TEMP_ENV_KEYS {
                    command.env(key, directory.path());
                }
                Some(directory)
            }
            Err(error) => return fail(format!("create private Codex terminal directory: {error}")),
        }
    } else {
        None
    };
    let activity = command.get_argv().first().and_then(|program| {
        crate::account::login_activity::Launch::for_program(
            program,
            command.get_argv().get(1).map(std::ffi::OsString::as_os_str),
            command.get_cwd().map(Path::new),
            |key| command.get_env(key).map(std::ffi::OsStr::to_owned),
            crate::account::login_activity::ProcessKind::Terminal,
        )
    });
    #[cfg(target_os = "macos")]
    let custody_marker = {
        let token = uuid::Uuid::new_v4().simple().to_string();
        command.env(CUSTODY_MARKER_ENV, &token);
        format!("{CUSTODY_MARKER_ENV}={token}").into_bytes()
    };
    #[cfg(test)]
    let stall = command
        .get_env("CAGENTS_TEST_STALL_TERMINAL_PREPARATION")
        .map(PathBuf::from);
    let (parked, mut child, master_owner) = match launch::ParkedRoot::prepare(command, size) {
        Ok(root) => root,
        Err(error) => return fail(format!("spawn {program}: {error}")),
    };
    let pid = child.id() as libc::pid_t;
    #[cfg(test)]
    if let Some(path) = stall {
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, format!("{} {pid}", std::process::id())).unwrap();
        std::fs::rename(temporary, path).unwrap();
        // SAFETY: stop only this dedicated test holder.
        unsafe { libc::raise(libc::SIGSTOP) };
    }

    // Dropping the gate before start leaves the stage with no recipe to exec.
    let cancel = |parked, mut child: Child| {
        drop(parked);
        let _ = child.kill();
        let _ = child.wait();
    };
    let pin = match PinnedChild::of(&child) {
        Ok(pin) => pin,
        Err(error) => {
            cancel(parked, child);
            return fail(format!("pin {program}: {error}"));
        }
    };
    if send(&control, &Report::Prepared { pid }, &[]).is_err() {
        cancel(parked, child);
        return 1;
    }
    let residence = match receive::<Request>(&control) {
        Ok(Some((
            Request::Publish {
                residence: Some(publication),
            },
            mut descriptors,
        ))) if descriptors.len() == 1
            && recovery
                .as_ref()
                .is_some_and(|recovery| recovery.source.id == publication.record.terminal)
            && publication.record.root.pid == pid =>
        {
            Some(Residence {
                directory: publication.directory.into(),
                listener: UnixListener::from(descriptors.pop().expect("one listener descriptor")),
                record: publication.record,
                socket_device: publication.socket_device,
                socket_inode: publication.socket_inode,
                retire_on_drop: true,
            })
        }
        Ok(Some((Request::Publish { residence: None }, descriptors)))
            if descriptors.is_empty() && recovery.is_none() =>
        {
            None
        }
        _ => {
            cancel(parked, child);
            return 1;
        }
    };
    let mut grant = [0];
    if (&control).read_exact(&mut grant).is_err() || grant != *b"G" {
        cancel(parked, child);
        return 1;
    }
    if let Err(error) = residence.as_ref().map_or(Ok(()), |residence| {
        crate::descriptor::keep_options_after_shutdown(residence.listener.as_fd()).and_then(|()| {
            // SO_PEERCRED records the identity that calls listen.
            // SAFETY: this is the bound local stream we just received.
            if unsafe { libc::listen(residence.listener.as_raw_fd(), 128) } == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })
    }) {
        cancel(parked, child);
        drop(residence);
        drop(conversation_reports);
        return fail(format!("listen on terminal holder socket: {error}"));
    }
    // Attach the macOS descendant watch while the root is still paused at its
    // launch gate, before it can exec user code or fork any child.
    #[cfg(target_os = "macos")]
    let orphans = match Orphans::attach(pid, custody_marker) {
        Ok(orphans) => Some(orphans),
        Err(error) => {
            cancel(parked, child);
            drop(residence);
            drop(conversation_reports);
            return fail(format!("watch terminal holder descendants: {error}"));
        }
    };
    let exec_uncertain = match parked.start(Some(&control), Instant::now() + START_TIMEOUT) {
        Ok(Ok(())) => false,
        Ok(Err(error)) => {
            let _ = child.wait();
            drop(residence);
            drop(conversation_reports);
            return fail(format!("spawn {program}: {error}"));
        }
        Err(_) => true,
    };
    if let Some(directory) = &mut private_tmp {
        directory.launched();
    }
    let master_fd = master_owner.as_fd();
    let master = master_owner.as_raw_fd();
    let history = residence.as_ref().and_then(|_| History::create(size).ok());
    let report_offer = conversation_reports.as_ref().map(Endpoint::offer);
    let started = Report::Started {
        protocol: PROTOCOL,
        pid,
        launch_directory: Some(launch_directory.0),
        root_started: RootPin::started(pin.process()),
        adopts_orphans: orphans.as_ref().is_some_and(Orphans::adopts_orphans),
        report_token: report_offer.map(|(token, _)| token),
    };
    let activity = activity.and_then(|activity| activity.started(pid as u32));
    let mut rights = vec![master_fd];
    rights.extend(RootPin::rights(pin.process()));
    rights.push(launch_directory.1.as_fd());
    rights.extend(history.as_ref().map(History::fd));
    rights.extend(report_offer.map(|(_, socket)| socket));
    if exec_uncertain {
        let _ = control.shutdown(std::net::Shutdown::Both);
    }
    let mut lost = exec_uncertain
        || crate::descriptor_frame::send_json_with_fds_until(
            &control,
            &started,
            &rights,
            Instant::now() + START_TIMEOUT,
            MAX_FRAME as usize,
            MAX_DESCRIPTORS,
            crate::descriptor_frame::FrameByteOrder::LittleEndian,
        )
        .is_err();

    drop(rights);
    let mut root = PtyRoot {
        pid,
        pin,
        exit: None,
        exited_survivors: Vec::new(),
        failed_start: false,
        private_tmp,
        temp_cleanup: None,
        activity,
        orphans,
        conversation_reports,
    };
    let mut cached_screen = None;
    let mut pending_replay: Option<Replay> = None;
    let mut control = control;
    let mut cleanup_proved = false;
    let mut await_failed_start_jobs = false;
    loop {
        let disposition = if lost {
            Attendance::Lost
        } else {
            attend(
                &control,
                &mut root,
                &mut cached_screen,
                &mut pending_replay,
                history.as_ref(),
            )
        };
        let disposition = if matches!(disposition, Attendance::ReleaseFailedStart) {
            if root.exit.is_none() && root.pin.exited().unwrap_or(false) {
                root.reap();
            }
            if root.failed_start_is_empty() {
                Attendance::Release
            } else if residence.is_some() {
                root.failed_start = true;
                Attendance::Lost
            } else {
                disposition
            }
        } else {
            disposition
        };
        let (socket, replay, baseline) = match disposition {
            Attendance::Release => break,
            Attendance::ReleaseFailedStart => {
                // No recovery endpoint exists. Closing the master hangs up
                // PTY users, then the holder waits out any redirected jobs.
                await_failed_start_jobs = true;
                break;
            }
            Attendance::ReleaseProved => {
                cleanup_proved = true;
                break;
            }
            Attendance::Lost => match &residence {
                Some(residence) => {
                    super::close_processes::freeze_journal::recover_for_holder(
                        &residence.directory,
                        &residence.record,
                        Duration::from_secs(2),
                    );
                    let replay = pending_replay
                        .take()
                        .filter(|replay| {
                            !replay.committed_written.is_some_and(|written| {
                                history
                                    .as_ref()
                                    .is_some_and(|history| history.written() != written)
                            })
                        })
                        .unwrap_or_else(|| {
                            let (screen, lost) = cached_screen.clone().unwrap_or_default();
                            Replay {
                                screen,
                                screen_lost: cached_screen.is_none() || lost,
                                ..Replay::default()
                            }
                        });
                    (
                        registry::socket(&residence.directory, residence.record.terminal),
                        replay,
                        None,
                    )
                }
                None => break,
            },
            Attendance::Detach {
                socket,
                screen,
                parser_size,
            } => (
                socket,
                Replay {
                    screen,
                    ..Replay::default()
                },
                Some(parser_size),
            ),
        };
        let listener = match &residence {
            Some(residence)
                if socket == registry::socket(&residence.directory, residence.record.terminal) =>
            {
                Ok(None)
            }
            Some(_) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "holder endpoint cannot change",
            )),
            None => crate::daemon::holder_registry::bind(&socket).map(Some),
        };
        let listener = match listener {
            Ok(listener) => listener,
            Err(error) => {
                let refusal = Report::Failed(format!("listen on {}: {error}", socket.display()));
                if send(&control, &refusal, &[]).is_err() {
                    break;
                }
                continue;
            }
        };
        if let (Some(parser_size), Some(history)) = (baseline, &history) {
            // Planned carry draws its screen at the live PTY size. If a
            // prior resize split the two sizes, that image is still usable
            // for carry but is not an exact baseline for a later replay.
            if let Some(size) = parser_size
                && master_size(master).is_ok_and(|pty| {
                    pty.cols == size.columns
                        && pty.rows == size.rows
                        && u32::from(pty.pixel_width)
                            == u32::from(pty.cols).saturating_mul(size.cell_width_px)
                        && u32::from(pty.pixel_height)
                            == u32::from(pty.rows).saturating_mul(size.cell_height_px)
                })
                && replay.screen.len() <= History::MAX_SCREEN_ENCODING
                && let Ok(bytes) = STANDARD.decode(&replay.screen)
            {
                history.reset(size, &bytes);
            } else {
                history.invalidate();
            }
        }
        if !replay.screen_lost
            && send(&control, &Report::Detached, &[]).is_err()
            && residence.is_none()
        {
            let _ = std::fs::remove_file(&socket);
            break;
        }
        drop(control);
        let listener = listener.as_ref().unwrap_or_else(|| {
            &residence
                .as_ref()
                .expect("registered terminal listener")
                .listener
        });
        let successor = await_successor(
            listener,
            master,
            &mut root,
            residence.as_ref().map(|residence| &residence.record),
            &mut recovery,
            replay,
            &launch_directory,
            history.as_ref(),
        );
        if residence.is_none() {
            let _ = std::fs::remove_file(&socket);
        }
        match successor {
            Some((successor, replay)) => {
                if residence.is_some() {
                    pending_replay = Some(replay);
                }
                // One whose program still ran at its adoption is a terminal
                // like any other from then on.
                root.failed_start &= root.exit.is_some();
                control = successor;
                lost = false;
            }
            None => break,
        }
    }
    drop(child);
    // The master closes with the holder, hanging up whatever is left on it.
    drop(master_owner);
    if await_failed_start_jobs {
        root.wait_until_empty();
    }
    if cleanup_proved && let (Some(residence), Some(recovery)) = (&residence, &recovery) {
        // The checked worker has already stopped its exact process family;
        // independently require that this holder reaped the root too.
        if root.exit.is_none() && root.pin.exited().unwrap_or(false) {
            root.reap();
        }
        if root.exit.is_some() {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut backoff = Duration::from_millis(100);
            let mut published = false;
            loop {
                let mut non_transient = false;
                if !published {
                    match registry::cleanup::publish(&residence.record, recovery) {
                        Ok(()) => published = true,
                        Err(error) => {
                            non_transient = is_non_transient_cleanup_error(&error);
                        }
                    }
                }
                if published {
                    match residence.retire() {
                        Ok(()) => break,
                        Err(error) => {
                            non_transient = error
                                .raw_os_error()
                                .is_some_and(is_non_transient_cleanup_errno);
                        }
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if non_transient || remaining.is_zero() {
                    let _ = residence.retire();
                    break;
                }
                thread::sleep(backoff.min(remaining));
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
    if let Some(cleanup) = root.temp_cleanup.take() {
        let _ = cleanup.join();
    }
    0
}

fn is_non_transient_cleanup_errno(errno: libc::c_int) -> bool {
    matches!(
        errno,
        libc::ENOENT | libc::EROFS | libc::EACCES | libc::ENOTDIR
    )
}

fn is_non_transient_cleanup_error(error: &str) -> bool {
    [libc::ENOENT, libc::EROFS, libc::EACCES, libc::ENOTDIR]
        .into_iter()
        .any(|errno| error.contains(&format!("(os error {errno})")))
}

fn await_mid_attach_exit(
    control: &UnixStream,
    deadline: Instant,
) -> Option<(libc::c_int, Vec<ExitedSurvivor>)> {
    match crate::descriptor_frame::receive_json_with_fds_until::<Report>(
        control,
        deadline,
        MAX_FRAME as usize,
        0,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    ) {
        Ok((
            Report::Exited {
                wait_status,
                survivors,
            },
            extra_fds,
        )) if extra_fds.is_empty() => Some((wait_status, survivors)),
        _ => None,
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
struct Replay {
    screen: String,
    output: Vec<u8>,
    screen_lost: bool,
    acknowledged_prefix: usize,
    protective: bool,
    uses_history: bool,
    committed_written: Option<usize>,
}

struct Handover {
    protective: bool,
    uses_history: bool,
}

impl Replay {
    fn has_history(&self, history: Option<&History>) -> bool {
        self.screen_lost && history.and_then(History::available).is_some()
    }
}

fn master_size(master: RawFd) -> io::Result<PtySize> {
    // SAFETY: master is a live PTY and the kernel initializes the winsize.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(master, libc::TIOCGWINSZ, &mut size) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(PtySize {
        rows: size.ws_row,
        cols: size.ws_col,
        pixel_width: size.ws_xpixel,
        pixel_height: size.ws_ypixel,
    })
}

/// Serves an attached daemon until it releases the terminal, which answers
/// `None`, or asks for it to be detached onto a socket, with its screen.
enum Attendance {
    Release,
    ReleaseProved,
    ReleaseFailedStart,
    Lost,
    Detach {
        socket: PathBuf,
        screen: String,
        parser_size: Option<TerminalSize>,
    },
}

fn attend(
    control: &UnixStream,
    root: &mut PtyRoot,
    cached_screen: &mut Option<(String, bool)>,
    pending_replay: &mut Option<Replay>,
    history: Option<&History>,
) -> Attendance {
    loop {
        let mut targets = [
            libc::pollfd {
                fd: control.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: root.poll_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: root.orphans_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: all three pollfds live for the duration of the call.
        if unsafe { libc::poll(targets.as_mut_ptr(), 3, -1) } == -1 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Attendance::Lost;
        }
        if targets[2].revents != 0 {
            root.reap_orphans();
        }
        if targets[1].revents != 0 {
            // A root this holder cannot reap leaves nothing to report: ending
            // the holder lets the daemon report that exit as unknown instead
            // of polling a pin that stays ready forever.
            let Some(wait_status) = root.reap() else {
                return Attendance::Release;
            };
            let _ = send(
                control,
                &Report::Exited {
                    wait_status,
                    survivors: root.exited_survivors.clone(),
                },
                &[],
            );
        }
        if targets[0].revents != 0 {
            let request = receive::<Request>(control);
            if matches!(&request, Ok(Some((Request::CommitAdoption, _)))) {
                let rollback =
                    history
                        .zip(pending_replay.as_ref())
                        .and_then(|(history, replay)| {
                            let unacknowledged = &replay.output[replay.acknowledged_prefix..];
                            (!unacknowledged.is_empty()).then(|| {
                                let detached = history.commit_detached(unacknowledged);
                                (history, detached)
                            })
                        });
                if send(control, &Report::AdoptionCommitted, &[]).is_ok() {
                    let keep_for_history_fallback = pending_replay.as_ref().is_some_and(|replay| {
                        replay.uses_history
                            && history.is_some_and(|history| history.available().is_none())
                    });
                    if let Some(replay) = pending_replay
                        .as_mut()
                        .filter(|replay| replay.protective || keep_for_history_fallback)
                    {
                        replay.acknowledged_prefix = replay.output.len();
                        replay.screen_lost = true;
                        replay.protective = false;
                        replay.committed_written = history.map(History::written);
                    } else {
                        *pending_replay = None;
                    }
                    continue;
                }
                if let Some((history, detached)) = rollback {
                    history.rollback_detached(detached);
                }
                return Attendance::Lost;
            }
            if let Ok(Some((
                Request::CacheScreen {
                    screen,
                    screen_lost,
                },
                _,
            ))) = &request
            {
                if root.exit.is_some() && screen.len() <= MAX_SCREEN.div_ceil(3) * 4 {
                    *cached_screen = Some((screen.clone(), *screen_lost));
                    *pending_replay = None;
                    if send(control, &Report::ScreenCached, &[]).is_ok() {
                        continue;
                    }
                    return Attendance::Lost;
                }
                if send(
                    control,
                    &Report::Failed("only a completed bounded screen can be retained".into()),
                    &[],
                )
                .is_ok()
                {
                    continue;
                }
                return Attendance::Lost;
            }
            return match request {
                Ok(Some((
                    Request::Detach {
                        socket,
                        screen,
                        parser_size,
                    },
                    _,
                ))) => Attendance::Detach {
                    socket,
                    screen,
                    parser_size,
                },
                Ok(Some((Request::ReleaseFailedStart, _))) => Attendance::ReleaseFailedStart,
                Ok(Some((Request::Release, _))) => Attendance::Release,
                Ok(Some((Request::ReleaseProved, _))) => Attendance::ReleaseProved,
                _ => Attendance::Lost,
            };
        }
    }
}

/// Registered holders retain live processes and completed results until an
/// authenticated successor attaches. Only legacy anonymous handoffs expire.
/// Output is bounded by backpressure and is delivered to the successor.
fn await_successor(
    listener: &UnixListener,
    master: RawFd,
    root: &mut PtyRoot,
    record: Option<&Record>,
    recovery: &mut Option<Recovery>,
    mut replay: Replay,
    launch_directory: &LaunchDirectoryPin,
    history: Option<&History>,
) -> Option<(UnixStream, Replay)> {
    let deadline = orphan_deadline(record.is_some(), Instant::now());
    let mut buffer = vec![0u8; 64 << 10];
    // The master reads EIO once the terminal's last process has closed it.
    let mut open = true;
    loop {
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return None;
        }
        let fresh = replay
            .output
            .len()
            .saturating_sub(replay.acknowledged_prefix);
        let remaining_budget = DETACHED_OUTPUT.saturating_sub(fresh).min(
            DETACHED_OUTPUT
                .saturating_mul(2)
                .saturating_sub(replay.output.len()),
        );
        let reading = open && remaining_budget > 0;
        let mut targets = [
            libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: root.poll_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if reading { master } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: root.orphans_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout = remaining.map_or(-1, |remaining| {
            remaining.as_millis().min(libc::c_int::MAX as u128) as libc::c_int
        });
        // SAFETY: all four pollfds live for the duration of the call.
        if unsafe { libc::poll(targets.as_mut_ptr(), 4, timeout) } == -1 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if targets[3].revents != 0 {
            root.reap_orphans();
        }
        if targets[1].revents != 0 {
            // As when attended: nothing to hand over is better than a spin.
            root.reap()?;
        }
        if targets[2].revents != 0 {
            let room = remaining_budget.min(buffer.len());
            // SAFETY: `buffer` has at least `room` writable bytes.
            match unsafe { libc::read(master, buffer.as_mut_ptr().cast(), room) } {
                read if read > 0 => replay.output.extend_from_slice(&buffer[..read as usize]),
                -1 if matches!(
                    io::Error::last_os_error().kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
                _ => open = false,
            }
        }
        if targets[0].revents != 0
            && let Ok((successor, _)) = crate::descriptor::accept(listener)
            && let Ok(Some(handover)) = hand_over_root(
                &successor,
                master,
                root,
                &replay,
                record,
                recovery,
                launch_directory,
                history,
            )
        {
            replay.protective = handover.protective;
            replay.uses_history = handover.uses_history;
            replay.committed_written = None;
            return Some((successor, replay));
        }
    }
}

fn orphan_deadline(registered: bool, now: Instant) -> Option<Instant> {
    (!registered).then(|| now + ADOPTION_GRACE)
}

#[cfg(target_os = "macos")]
fn refresh_exited_survivors(
    exit: Option<libc::c_int>,
    exited_survivors: &mut Vec<ExitedSurvivor>,
    orphans: &mut Option<Orphans>,
) {
    if exit.is_none() {
        return;
    }
    exited_survivors.retain(|survivor| {
        u32::try_from(survivor.pid)
            .ok()
            .and_then(|pid| crate::pinned_process::exited_since(pid, survivor.start).ok())
            != Some(true)
    });
    if let Some(orphans) = orphans {
        for survivor in orphans.capture_tracked_survivors() {
            if exited_survivors.len() >= super::close_processes::MAX_PINNED_FAMILY {
                break;
            }
            if !exited_survivors
                .iter()
                .any(|existing| existing.pid == survivor.pid && existing.start == survivor.start)
            {
                exited_survivors.push(survivor);
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn refresh_exited_survivors(
    _exit: Option<libc::c_int>,
    _exited_survivors: &mut Vec<ExitedSurvivor>,
    _orphans: &mut Option<Orphans>,
) {
}

#[allow(clippy::too_many_arguments)]
fn hand_over_root(
    successor: &UnixStream,
    master: RawFd,
    root: &mut PtyRoot,
    replay: &Replay,
    record: Option<&Record>,
    recovery: &mut Option<Recovery>,
    launch_directory: &LaunchDirectoryPin,
    history: Option<&History>,
) -> io::Result<Option<Handover>> {
    let adopts_orphans = root.adopts_orphans();
    let failed_start = root.failed_start;
    let PtyRoot {
        pid,
        pin,
        exit,
        exited_survivors,
        failed_start: _,
        private_tmp,
        temp_cleanup,
        activity,
        orphans,
        conversation_reports,
    } = root;
    hand_over_with(
        successor,
        master,
        *pid,
        pin.process(),
        replay,
        record,
        recovery,
        launch_directory,
        adopts_orphans,
        failed_start,
        history,
        conversation_reports.as_ref(),
        || {
            if exit.is_none() && pin.exited().unwrap_or(false) {
                let survivors = orphans
                    .as_mut()
                    .map_or_else(Vec::new, |orphans| orphans.capture_pre_reap_survivors(*pid));
                if let Some(status) = reap(*pid) {
                    *exit = Some(status);
                    *exited_survivors = survivors;
                    if let Some(activity) = activity.take() {
                        activity.reaped();
                    }
                    if let Some(private_tmp) = private_tmp.take() {
                        *temp_cleanup = private_tmp.reclaim_in_background();
                    }
                    if let Some(orphans) = orphans.as_mut() {
                        orphans.reap(None);
                    }
                }
            }
            refresh_exited_survivors(*exit, exited_survivors, orphans);
            (*exit, exited_survivors.clone())
        },
    )
}

/// Gives a connecting successor the terminal, if it is this user's and asks
/// for it properly.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn hand_over(
    successor: &UnixStream,
    master: RawFd,
    pid: libc::pid_t,
    root: &PinnedProcess,
    exit: Option<libc::c_int>,
    exited_survivors: &[ExitedSurvivor],
    replay: &Replay,
    record: Option<&Record>,
    recovery: &mut Option<Recovery>,
    launch_directory: &LaunchDirectoryPin,
    adopts_orphans: bool,
    history: Option<&History>,
    conversation_reports: Option<&Endpoint>,
) -> io::Result<Option<bool>> {
    hand_over_with(
        successor,
        master,
        pid,
        root,
        replay,
        record,
        recovery,
        launch_directory,
        adopts_orphans,
        false,
        history,
        conversation_reports,
        || (exit, exited_survivors.to_vec()),
    )
    .map(|handover| handover.map(|handover| handover.protective))
}

#[allow(clippy::too_many_arguments)]
fn hand_over_with(
    successor: &UnixStream,
    master: RawFd,
    pid: libc::pid_t,
    root: &PinnedProcess,
    replay: &Replay,
    record: Option<&Record>,
    recovery: &mut Option<Recovery>,
    launch_directory: &LaunchDirectoryPin,
    adopts_orphans: bool,
    failed_start: bool,
    history: Option<&History>,
    conversation_reports: Option<&Endpoint>,
    observe_exit: impl FnOnce() -> (Option<libc::c_int>, Vec<ExitedSurvivor>),
) -> io::Result<Option<Handover>> {
    // SAFETY: getuid cannot fail.
    let peer = peer_credentials(successor)?;
    if peer.uid != unsafe { libc::getuid() } {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let deadline = Instant::now() + HANDOVER_TIMEOUT;
    let request = crate::descriptor_frame::receive_json_with_fds_until::<Request>(
        successor,
        deadline,
        MAX_FRAME as usize,
        0,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .map_err(io::Error::other)?;
    let accepts_history_for = |history_version: u32, macos_history: bool| {
        history_version == HISTORY_VERSION && (!cfg!(target_os = "macos") || macos_history)
    };
    let (proposed, protective, accepts_history, accepts_reports) = match Some(request) {
        Some((
            Request::Inspect {
                proof,
                omit_history,
                archive_reference,
                history_version,
                macos_history,
            },
            _,
        )) => {
            let (Some(record), Some(recovery)) = (record, recovery.as_ref()) else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            authorize_successor(peer.pid as libc::pid_t, &proof)?;
            let mut recovery = if omit_history {
                Recovery {
                    source: recovery.source.clone(),
                    previous_sources: Vec::new(),
                    relaunches: Vec::new(),
                    options: recovery.options.clone(),
                    execution_environment: recovery.execution_environment.clone(),
                    execution_recipe: recovery.execution_recipe.clone(),
                    archived_history: None,
                    launched_ceiling: recovery.launched_ceiling.clone(),
                }
            } else if archive_reference {
                recovery.clone()
            } else {
                recovery.clone().with_history().map_err(io::Error::other)?
            };
            // Size belongs to the live PTY, not the original spawn recipe.
            let size = master_size(master)?;
            recovery.options.columns = size.cols.max(1);
            recovery.options.rows = size.rows.max(1);
            if size.pixel_width > 0 {
                recovery.options.cell_width_px =
                    u32::from(size.pixel_width / size.cols.max(1)).max(1);
            }
            if size.pixel_height > 0 {
                recovery.options.cell_height_px =
                    u32::from(size.pixel_height / size.rows.max(1)).max(1);
            }
            crate::descriptor_frame::send_json_with_fds_until(
                successor,
                &Report::Inspected {
                    record: record.clone(),
                    recovery: Box::new(recovery),
                    screen_lost: replay.screen_lost
                        && !(accepts_history_for(history_version, macos_history)
                            && replay.has_history(history)),
                    protects_replay: true,
                    archives_history: true,
                },
                &[],
                deadline,
                MAX_FRAME as usize,
                0,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )
            .map_err(io::Error::other)?;
            return Ok(None);
        }
        Some((
            Request::Attach {
                protocol,
                recovery: proposed,
                protect_replay,
                history_version,
                macos_history,
                conversation_reports,
            },
            _,
        )) if protocol >= PROTOCOL => (
            proposed,
            record.is_some() && protect_replay,
            accepts_history_for(history_version, macos_history),
            conversation_reports,
        ),
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    if let (Some(record), Some(current)) = (record, recovery.as_ref()) {
        let next = proposed.as_ref().ok_or(io::ErrorKind::PermissionDenied)?;
        next.validate(&record.boot, record.terminal)
            .map_err(io::Error::other)?;
        authorize_successor(
            peer.pid as libc::pid_t,
            &next
                .source
                .continuity
                .live_proof()
                .ok_or(io::ErrorKind::PermissionDenied)?,
        )?;
        // The service may be of a version that knows less of them than this
        // holder does.
        let same_execution = match (&next.execution_recipe, &current.execution_recipe) {
            (Some(next), Some(current)) => next.starts_the_same(current),
            (None, None) => true,
            _ => false,
        };
        if !next.source.launch.starts_the_same(&current.source.launch)
            || !same_execution
            || (!next.source.same_ownership(&current.source)
                && !next.previous_sources.iter().any(|source| {
                    source.id == current.source.id
                        && source.launch.starts_the_same(&current.source.launch)
                        && source.continuity.live_proof() == current.source.continuity.live_proof()
                }))
            || !next.preserves_history(current).map_err(io::Error::other)?
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "holder adoption does not preserve its issued lineage",
            ));
        }
    }
    // Older clients already draw the screen without processing its PTY
    // effects or transcript. Keep previously acknowledged output in that
    // same presentation payload; only output observed since then is fresh.
    let (presented, fresh) = replay.output.split_at(replay.acknowledged_prefix);
    let replay_history = accepts_history && replay.has_history(history);
    let screen = if presented.is_empty() {
        replay.screen.clone()
    } else {
        let mut screen = STANDARD
            .decode(&replay.screen)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        screen.extend_from_slice(presented);
        STANDARD.encode(screen)
    };
    // Protocol 5 adopters that predate reporting still expect the original
    // rights. Keep the endpoint in the holder even if they cannot read it.
    let report_offer = conversation_reports
        .filter(|_| accepts_reports)
        .map(Endpoint::offer);
    let (exit, exited_survivors) = observe_exit();
    let attached = Report::Attached {
        protocol: PROTOCOL,
        pid,
        exited: exit,
        screen,
        output: STANDARD.encode(fresh),
        screen_lost: replay.screen_lost && !replay_history,
        replay_history,
        launch_directory: Some(launch_directory.0),
        root_started: RootPin::started(root),
        adopts_orphans,
        report_token: report_offer.map(|(token, _)| token),
        exited_survivors,
        failed_start,
    };
    // SAFETY: the caller owns this live master for the whole bounded send.
    let master = unsafe { std::os::fd::BorrowedFd::borrow_raw(master) };
    let mut rights = vec![master];
    rights.extend(RootPin::rights(root));
    rights.push(launch_directory.1.as_fd());
    if accepts_history {
        rights.extend(history.map(History::fd));
    }
    rights.extend(report_offer.map(|(_, socket)| socket));
    crate::descriptor_frame::send_json_with_fds_until(
        successor,
        &attached,
        &rights,
        deadline,
        MAX_FRAME as usize,
        MAX_DESCRIPTORS,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .map_err(io::Error::other)?;
    if !accepts_history && let Some(history) = history {
        // A rollback daemon reads directly but does not publish read offsets.
        history.invalidate();
    }
    if let Some(mut proposed) = proposed {
        // What the terminal was allowed at its start stays as it was noted
        // then, whatever the daemon taking it over makes of it.
        let launched = recovery.take().and_then(|held| held.launched_ceiling);
        proposed.launched_ceiling = launched.or(proposed.launched_ceiling);
        *recovery = Some(proposed);
    }
    Ok(Some(Handover {
        protective,
        uses_history: accepts_history && history.is_some(),
    }))
}

const MAX_CACHED_INSPECTIONS: usize = 128;

struct CachedInspection {
    socket: PathBuf,
    record: Record,
    proof: crate::model::HostSessionProof,
    recovery: Recovery,
    archives_history: bool,
    inspected_at: Instant,
}

fn recent_inspections() -> &'static Mutex<VecDeque<CachedInspection>> {
    static CACHE: OnceLock<Mutex<VecDeque<CachedInspection>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn cache_inspection(
    socket: &Path,
    record: &Record,
    proof: &crate::model::HostSessionProof,
    recovery: Recovery,
    archives_history: bool,
) {
    let now = Instant::now();
    let mut cache = recent_inspections()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|entry| {
        now.saturating_duration_since(entry.inspected_at) < HANDOVER_TIMEOUT
            && entry.socket != socket
            && entry.record.terminal != record.terminal
    });
    if cache.len() >= MAX_CACHED_INSPECTIONS {
        cache.pop_front();
    }
    cache.push_back(CachedInspection {
        socket: socket.to_path_buf(),
        record: record.clone(),
        proof: proof.clone(),
        recovery,
        archives_history,
        inspected_at: now,
    });
}

fn invalidate_cached_inspection(socket: &Path, terminal: crate::model::TerminalId) {
    let mut cache = recent_inspections()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|entry| entry.socket != socket && entry.record.terminal != terminal);
}

fn take_cached_inspection(
    socket: &Path,
    record: &Record,
    proof: &crate::model::HostSessionProof,
) -> Option<(Recovery, bool)> {
    let now = Instant::now();
    let mut matched = None;
    {
        let mut cache = recent_inspections()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut kept = VecDeque::with_capacity(cache.len());
        while let Some(entry) = cache.pop_front() {
            if now.saturating_duration_since(entry.inspected_at) >= HANDOVER_TIMEOUT {
                continue;
            }
            if entry.socket == socket || entry.record.terminal == record.terminal {
                if entry.socket == socket && entry.record == *record && entry.proof == *proof {
                    matched = Some((entry.recovery, entry.archives_history));
                }
                continue;
            }
            kept.push_back(entry);
        }
        *cache = kept;
    }
    matched.filter(|_| record.holder.is_current())
}

/// Reads only the memory of a proven orphan holder; does not adopt or release it.
pub fn inspect(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
) -> Result<(Recovery, bool), String> {
    inspect_until(socket, expected, proof, Instant::now() + HANDOVER_TIMEOUT)
}

/// [`inspect`] of a holder that has until `deadline` to answer.
pub fn inspect_until(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
    deadline: Instant,
) -> Result<(Recovery, bool), String> {
    let (mut recovery, lost, _, archives_history) =
        inspect_replay_until(socket, expected, proof, false, deadline)?;
    let raw = recovery.clone();
    if !archives_history {
        recovery.archived_history = recovery.legacy_history(expected)?.flatten();
    }
    let expanded = recovery.with_history()?;
    cache_inspection(socket, expected, proof, raw, archives_history);
    Ok((expanded, lost))
}

/// Reads only the immediate issuing owner and its execution settings.
pub fn inspect_current(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
) -> Result<(Recovery, bool), String> {
    inspect_replay(socket, expected, proof, true).map(|(recovery, lost, _, _)| (recovery, lost))
}

#[cfg(target_os = "macos")]
pub fn protects_replay(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
) -> Result<bool, String> {
    inspect_replay(socket, expected, proof, true).map(|(_, _, supported, _)| supported)
}

fn prepare_registered_adoption_from(
    record: &Record,
    proof: &crate::model::HostSessionProof,
    recovery: Recovery,
    mut current: Recovery,
    archives_history: bool,
) -> Result<Recovery, String> {
    if archives_history {
        return recovery.transfer_history_from(&current);
    }

    // The first transfer to a new daemon keeps a legacy holder's inline
    // history usable by an old rollback reader. Later transfers can keep
    // archived history because the issuing daemon understands this binding.
    let current_binding = current.legacy_history(record)?;
    let migrated = current_binding.is_some();
    current.archived_history = current_binding.flatten();
    let same_owner = current.source.continuity.live_proof().as_ref() == Some(proof);
    let recovery = if migrated {
        recovery.transfer_history_from(&current)?
    } else {
        recovery
    };
    if !same_owner {
        recovery.bind_legacy_history(record)?;
    }
    Ok(recovery)
}

fn inspect_replay(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
    omit_history: bool,
) -> Result<(Recovery, bool, bool, bool), String> {
    let deadline = Instant::now() + HANDOVER_TIMEOUT;
    inspect_replay_until(socket, expected, proof, omit_history, deadline)
}

fn inspect_replay_until(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
    omit_history: bool,
    deadline: Instant,
) -> Result<(Recovery, bool, bool, bool), String> {
    if !expected.holder.is_current() {
        return Err("holder socket does not belong to the recorded process".into());
    }
    let control = crate::daemon::holder_registry::connect_until(socket, deadline)
        .map_err(|error| error.to_string())?;
    let peer = peer_credentials(&control).map_err(|error| error.to_string())?;
    if peer.uid != crate::daemon::current_uid()
        || i64::from(peer.pid) != i64::from(expected.holder.pid)
        || !expected.holder.is_current()
    {
        return Err("holder socket does not belong to the recorded process".into());
    }
    crate::descriptor_frame::send_json_with_fds_until(
        &control,
        &Request::Inspect {
            proof: proof.clone(),
            omit_history,
            archive_reference: true,
            history_version: HISTORY_VERSION,
            macos_history: cfg!(target_os = "macos"),
        },
        &[],
        deadline,
        MAX_FRAME as usize,
        0,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )?;
    let (
        Report::Inspected {
            record,
            recovery,
            screen_lost,
            protects_replay,
            archives_history,
        },
        descriptors,
    ) = crate::descriptor_frame::receive_json_with_fds_until::<Report>(
        &control,
        deadline,
        MAX_FRAME as usize,
        0,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )?
    else {
        return Err("holder did not return discovery evidence".into());
    };
    if !descriptors.is_empty() || record != *expected {
        return Err("holder discovery evidence changed".into());
    }
    recovery.validate(&record.boot, record.terminal)?;
    let mut recovery = *recovery;
    // An older holder ignores the selector and returns its legacy response.
    if omit_history {
        recovery.previous_sources.clear();
        recovery.relaunches.clear();
        recovery.archived_history = None;
    }
    Ok((recovery, screen_lost, protects_replay, archives_history))
}

fn authorize_successor(pid: i32, proof: &crate::model::HostSessionProof) -> io::Result<()> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(io::Error::other)?;
    let owner = crate::daemon::lease_owner(&paths.lock, proof).map_err(io::Error::other)?;
    if u32::try_from(pid).ok() != Some(owner) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder caller does not own the daemon lease",
        ));
    }
    Ok(())
}

/// Reaps the root once its pin says it exited, returning its wait status.
fn reap(pid: libc::pid_t) -> Option<libc::c_int> {
    let mut wait_status = 0;
    loop {
        // SAFETY: the root is this holder's child, and its pin reported its
        // exit.
        match unsafe { libc::waitpid(pid, &mut wait_status, 0) } {
            reaped if reaped == pid => return Some(wait_status),
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}

fn send(control: &UnixStream, message: &impl Serialize, descriptors: &[RawFd]) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    let length = u32::try_from(body.len())
        .ok()
        .filter(|&length| length <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "message too large"))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    let mut sent = 0;
    while sent < frame.len() {
        // Descriptors ride on the frame's first byte, so only the first call
        // carries them.
        let attached = if sent == 0 { descriptors } else { &[] };
        match send_with_descriptors(control, &frame[sent..], attached) {
            Ok(count) => sent += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Reads one message, or `None` when the peer hung up between messages.
fn receive<T: DeserializeOwned>(control: &UnixStream) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut header = [0u8; 4];
    let mut descriptors = Vec::new();
    let mut filled = 0;
    while filled < header.len() {
        match receive_with_descriptors(control, &mut header[filled..], &mut descriptors) {
            Ok(0) if filled == 0 && descriptors.is_empty() => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let length = u32::from_le_bytes(header);
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0; length as usize];
    (&*control).read_exact(&mut body)?;
    let message = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some((message, descriptors)))
}

fn send_with_descriptors(
    control: &UnixStream,
    bytes: &[u8],
    descriptors: &[RawFd],
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr().cast_mut().cast(),
        iov_len: bytes.len(),
    };
    // u64 words keep the control buffer aligned for cmsghdr.
    let mut space = [0u64; 8];
    // SAFETY: a zeroed msghdr is valid; every pointer set below outlives
    // sendmsg, and the control message is written within `space`, which
    // CMSG_SPACE of at most MAX_DESCRIPTORS descriptors fits.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        if !descriptors.is_empty() {
            assert!(descriptors.len() <= MAX_DESCRIPTORS);
            let payload = std::mem::size_of_val(descriptors) as libc::c_uint;
            message.msg_control = space.as_mut_ptr().cast();
            message.msg_controllen = libc::CMSG_SPACE(payload) as _;
            let header = libc::CMSG_FIRSTHDR(&message);
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(payload) as _;
            std::ptr::copy_nonoverlapping(
                descriptors.as_ptr(),
                libc::CMSG_DATA(header).cast::<RawFd>(),
                descriptors.len(),
            );
        }
        match libc::sendmsg(control.as_raw_fd(), &message, libc::MSG_NOSIGNAL) {
            -1 => Err(io::Error::last_os_error()),
            sent => Ok(sent as usize),
        }
    }
}

fn receive_with_descriptors(
    control: &UnixStream,
    bytes: &mut [u8],
    descriptors: &mut Vec<OwnedFd>,
) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut space = [0u64; 8];
    // SAFETY: as in `send_with_descriptors`; the kernel writes at most
    // `msg_controllen` bytes of control data into `space`, and each
    // descriptor it reports is new to this process and owned from here on.
    unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = space.as_mut_ptr().cast();
        message.msg_controllen = std::mem::size_of_val(&space) as _;
        let received = libc::recvmsg(control.as_raw_fd(), &mut message, RECEIVE_CLOSE_ON_EXEC);
        if received == -1 {
            return Err(io::Error::last_os_error());
        }
        let first = descriptors.len();
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                let count = ((*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<RawFd>();
                for index in 0..count {
                    descriptors.push(OwnedFd::from_raw_fd(data.add(index).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
        // Darwin has no flag to receive descriptors close-on-exec.
        #[cfg(target_os = "macos")]
        for descriptor in &descriptors[first..] {
            crate::descriptor::set_close_on_exec(descriptor.as_fd())?;
        }
        #[cfg(target_os = "linux")]
        let _ = first;
        if message.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "control message truncated",
            ));
        }
        Ok(received as usize)
    }
}

#[cfg(target_os = "linux")]
const RECEIVE_CLOSE_ON_EXEC: libc::c_int = libc::MSG_CMSG_CLOEXEC;
/// Darwin has no flag to receive descriptors close-on-exec, so each is marked
/// right after `recvmsg` returns. A program another thread of the daemon
/// executes in between could inherit one and keep it open. No pin crosses
/// this socket on Darwin; see [`RootPin`].
#[cfg(target_os = "macos")]
const RECEIVE_CLOSE_ON_EXEC: libc::c_int = 0;

/// Last resort for a cancelled, unpublished holder the reaper could not take:
/// a pidfd could not be opened (for example at the descriptor limit), or the
/// reaper refused the handoff. Its exit is still owed, so wait on it on a
/// thread of its own rather than drop the only handle and leave a zombie.
/// The credit goes back now: the holder owns nothing, and shutdown must not
/// wait on a child that may be stuck in uninterruptible I/O.
fn reap_cancelled_holder(mut child: Child, reservation: crate::daemon::child_reaper::Reservation) {
    drop(reservation);
    let pid = child.id();
    if let Err(error) = std::thread::Builder::new()
        .name("cagents-holder-reap".into())
        .spawn(move || {
            let _ = child.wait();
        })
    {
        tracing::warn!(pid, %error, "could not start a thread to reap the cancelled holder");
    }
}

#[cfg(test)]
mod tests;
