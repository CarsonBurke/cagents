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
mod watch;
use orphans::Orphans;
use watch::Watch;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender};
use portable_pty::{ExitStatus, PtySize};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{
    ChildExit, TerminalSize,
    conversation_reports::{Endpoint, Token},
    crash_history::History,
};
use crate::model::agent_recovery::reports::REPORTER_ENV;
use crate::pinned_process::{PinnedChild, PinnedProcess, peer_credentials};
use crate::terminal::{
    SPAWN_START_TIMEOUT as START_TIMEOUT,
    holder::{self as registry, Record, Recovery},
};

/// The argument that makes an image serve as a holder. Deliberately not a
/// word a test filter or a person would type.
const ARGUMENT: &str = "--cagents-terminal-holder";
/// Protocol 1 holders could not be detached.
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
    },
    Publish {
        residence: Option<PublishedResidence>,
    },
    /// The daemon no longer needs the terminal. The holder exits, closing its
    /// master; any process still on the terminal is hung up.
    Release,
    /// A fresh launch failed before its worker could take custody.
    /// Release only if the holder has independently confirmed an empty family.
    #[cfg(target_os = "linux")]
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
        conversation_reports: bool,
    },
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
    command: CommandBuilder,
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
    let prepared = crate::descriptor_frame::send_json_with_fds_until(
        &holder.control,
        &Request::Spawn {
            command,
            size,
            recovery,
            isolate_codex_tmp,
            launch_directory: expected_directory,
        },
        directory_fd.as_slice(),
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
    if let Some(mut residence) = residence.take() {
        residence.retire_on_drop = false;
        holder.record = Some(residence.record.clone());
        holder.fresh_start_pending = true;
    }
    let (report, mut descriptors) = receive_start(&holder.control)
        .map_err(|error| format!("start terminal holder: {error}"))?;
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
        exits,
        launch_directory,
        adopts_orphans,
        history,
        conversation_reports,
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
    if let Some(record) = &evidence
        && record.application != crate::instance::APPLICATION_ID
    {
        let next = recovery
            .as_ref()
            .ok_or("Cross-role adoption requires issued recovery lineage")?;
        let proof = next
            .source
            .continuity
            .live_proof()
            .ok_or("Cross-role adoption has no successor proof")?;
        let (original, _) = inspect_current(socket, record, &proof)?;
        if next.execution_recipe != original.execution_recipe
            || next.execution_environment != original.execution_environment
            || next.source.launch != original.source.launch
            || (next.source != original.source && !next.previous_sources.contains(&original.source))
        {
            return Err(
                "Cross-role adoption does not retain the holder's exact issued source".into(),
            );
        }
        original_role = crate::daemon::holder_registry::OriginalRole::authenticated(
            record,
            &original
                .source
                .continuity
                .live_proof()
                .ok_or("Original holder source has no proof")?,
            &proof,
        )?;
    }
    let recovery = match (&evidence, recovery) {
        (Some(record), Some(recovery)) => {
            Some(prepare_registered_adoption(socket, record, recovery)?)
        }
        (_, recovery) => recovery,
    };
    let failed =
        |error: io::Error| format!("adopt terminal holder at {}: {error}", socket.display());
    let control = crate::daemon::holder_registry::connect(socket).map_err(failed)?;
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
    let deadline = Instant::now() + HANDOVER_TIMEOUT;
    let request = Request::Attach {
        protocol: PROTOCOL,
        recovery,
        protect_replay: protect_replay && evidence.is_some(),
        history_version,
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
    if evidence.as_ref().is_some_and(|record| {
        record.root.pid != pid || (exited.is_none() && !record.root.is_current())
    }) {
        return Err("holder root process no longer matches discovery evidence".into());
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
    holder.protocol = protocol;
    holder.adoption_pending = evidence.is_some();
    holder.registered = evidence.is_some();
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
        exits,
        launch_directory,
        adopts_orphans,
        history,
        conversation_reports,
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
fn watched(
    mut holder: Holder,
    pid: libc::pid_t,
    root_started: Option<u64>,
    descriptors: Vec<OwnedFd>,
    exited: Option<libc::c_int>,
    exits: Sender<ChildExit>,
    launch_directory: Option<crate::agent_execution::DirectoryIdentity>,
    adopts_orphans: bool,
    history: Option<Arc<History>>,
    conversation_reports: Option<(Token, OwnedFd)>,
) -> Result<Held, String> {
    let (master, root, launch_directory) = decode_held_descriptors(
        holder.protocol,
        pid,
        root_started,
        launch_directory,
        descriptors,
    )?;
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
    Ok(Held {
        master: PtyMaster(master),
        child: HeldChild {
            pid,
            pin: root,
            reaper,
        },
        holder,
        launch_directory,
        history,
        conversation_reports,
    })
}

fn offered_history(descriptors: &mut Vec<OwnedFd>) -> io::Result<Option<Arc<History>>> {
    // The optional report socket has already been removed. Linux history
    // follows the PTY master, root pin and launch directory.
    if cfg!(target_os = "linux") && descriptors.len() == 4 {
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
    registered: bool,
    screen_lost: bool,
    cleanup_proved: bool,
    record: Option<Record>,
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
        #[cfg(target_os = "linux")]
        let cleanup = {
            // Capture is best effort. It can race the exact root's reap, and
            // an empty session cannot prove its detached jobs are gone.
            if let Err(error) = stopped
                && !matches!(child.pin.reaped(), Ok(true))
            {
                tracing::debug!(%error, "could not stop the failed terminal startup family");
            }
            self.release_failed_start()
        };
        #[cfg(target_os = "macos")]
        let cleanup = {
            // Darwin has no subreaper. Use the pinned family while the root
            // lives and the session census after reap. A process that leaves
            // the session and is reparented before observation can escape it.
            stopped
                .or_else(|error| match child.pin.reaped() {
                    Ok(true) => Ok(()),
                    _ => Err(error),
                })
                .and_then(|()| super::confirm_exited_family(child, deadline))
        };
        match cleanup {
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
                    #[cfg(target_os = "linux")]
                    self.leave_for_successor();
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn release_failed_start(&self) -> Result<(), String> {
        // The holder is the sole waiter for the root and its adopted jobs.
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
            registered: false,
            screen_lost: false,
            cleanup_proved: false,
            record: None,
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
}

impl HeldChild {
    pub(super) fn pid(&self) -> libc::pid_t {
        self.pid
    }

    pub(super) fn reaper(&self) -> Option<&super::close_processes::FamilyReaper> {
        self.reaper.as_ref()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn foreground_group(&self, master: &PtyMaster) -> Option<libc::pid_t> {
        use std::os::unix::{ffi::OsStrExt, fs::FileTypeExt};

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
            let Some(previous) = registry::evidence(&socket)?.filter(|previous| {
                [&previous.holder, &previous.root]
                    .into_iter()
                    .all(|process| match registry::Process::read(process.pid) {
                        Ok(current) => current != *process,
                        Err(error) => error.kind() == io::ErrorKind::NotFound,
                    })
            }) else {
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
                let _ = std::fs::remove_file(&socket);
                let _ = record.remove_record(&directory);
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
                if metadata.dev() == self.socket_device && metadata.ino() == self.socket_inode =>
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
    private_tmp: Option<crate::daemon::codex_temp::PrivateDir>,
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
        let status = reap(self.pid)?;
        self.exit = Some(status);
        if let Some(activity) = self.activity.take() {
            activity.reaped();
        }
        drop(self.private_tmp.take());
        // An exited root waiting to be reaped can hide exited orphans.
        self.reap_orphans();
        Some(status)
    }

    /// Readable when a child of this holder may have exited.
    fn orphans_fd(&self) -> RawFd {
        self.orphans.as_ref().map_or(-1, Orphans::readiness)
    }

    fn reap_orphans(&self) {
        if let Some(orphans) = &self.orphans {
            // Once reaped, the root's pid can name an adopted orphan.
            orphans.reap(self.exit.is_none().then_some(self.pid));
        }
    }

    fn adopts_orphans(&self) -> bool {
        self.orphans.is_some()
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
    #[cfg(target_os = "macos")]
    let orphans: Option<Orphans> = None;
    let (command, size, mut recovery, isolate_codex_tmp, approved_directory, mut descriptors) =
        match receive::<Request>(&control) {
            Ok(Some((
                Request::Spawn {
                    command,
                    size,
                    recovery,
                    isolate_codex_tmp,
                    launch_directory,
                },
                descriptors,
            ))) => (
                command,
                size,
                recovery,
                isolate_codex_tmp,
                launch_directory,
                descriptors,
            ),
            _ => return 1,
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
    let conversation_reports = if command.get_env(REPORTER_ENV).is_some() {
        match Endpoint::bind(&mut command) {
            Ok(endpoint) => Some(endpoint),
            Err(error) => {
                command.env_remove(REPORTER_ENV);
                tracing::debug!(%error, "Conversation reporting is unavailable for this terminal");
                None
            }
        }
    } else {
        None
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
    if let Some(residence) = &residence {
        let listen = crate::descriptor::keep_options_after_shutdown(residence.listener.as_fd())
            .and_then(|()| {
                // SO_PEERCRED records the identity that calls listen.
                // SAFETY: this is the bound local stream we just received.
                if unsafe { libc::listen(residence.listener.as_raw_fd(), 128) } == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        if let Err(error) = listen {
            cancel(parked, child);
            return fail(format!("listen on terminal holder socket: {error}"));
        }
    }
    let exec_uncertain = match parked.start(Some(&control), Instant::now() + START_TIMEOUT) {
        Ok(Ok(())) => false,
        Ok(Err(error)) => {
            let _ = child.wait();
            drop(residence);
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
        adopts_orphans: orphans.is_some(),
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
        private_tmp,
        activity,
        orphans,
        conversation_reports,
    };
    let mut cached_screen = None;
    let mut pending_replay: Option<Replay> = None;
    let mut control = control;
    let mut cleanup_proved = false;
    #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        let disposition = if matches!(disposition, Attendance::ReleaseFailedStart) {
            if root.exit.is_none() && root.pin.exited().unwrap_or(false) {
                root.reap();
            }
            if root.exit.is_some() && Orphans::reap_to_empty() {
                Attendance::Release
            } else if residence.is_some() {
                Attendance::Lost
            } else {
                disposition
            }
        } else {
            disposition
        };
        let (socket, replay, baseline) = match disposition {
            Attendance::Release => break,
            #[cfg(target_os = "linux")]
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
                    let replay = pending_replay.take().unwrap_or_else(|| {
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
                control = successor;
                lost = false;
            }
            None => break,
        }
    }
    drop(child);
    // The master closes with the holder, hanging up whatever is left on it.
    drop(master_owner);
    #[cfg(target_os = "linux")]
    if await_failed_start_jobs {
        Orphans::wait_until_empty();
    }
    if cleanup_proved && let (Some(residence), Some(recovery)) = (&residence, &recovery) {
        // The checked worker has already stopped its exact process family;
        // independently require that this holder reaped the root too.
        if root.exit.is_none() && root.pin.exited().unwrap_or(false) {
            root.reap();
        }
        if root.exit.is_some() {
            loop {
                if registry::cleanup::publish(&residence.record, recovery).is_ok()
                    && residence.retire().is_ok()
                {
                    break;
                }
                // A failed durable write retains this exact small owner;
                // callers time out honestly and can retry its receipt.
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    0
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq))]
struct Replay {
    screen: String,
    output: Vec<u8>,
    screen_lost: bool,
    acknowledged_prefix: usize,
    protective: bool,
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
    #[cfg(target_os = "linux")]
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
            let _ = send(control, &Report::Exited { wait_status }, &[]);
        }
        if targets[0].revents != 0 {
            let request = receive::<Request>(control);
            if matches!(&request, Ok(Some((Request::CommitAdoption, _)))) {
                let rollback = history
                    .zip(pending_replay.as_ref())
                    .map(|(history, replay)| {
                        let detached =
                            history.commit_detached(&replay.output[replay.acknowledged_prefix..]);
                        (history, detached)
                    });
                if send(control, &Report::AdoptionCommitted, &[]).is_ok() {
                    if let Some(replay) = pending_replay.as_mut().filter(|replay| replay.protective)
                    {
                        replay.acknowledged_prefix = replay.output.len();
                        replay.screen_lost = true;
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
                #[cfg(target_os = "linux")]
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
        let reading = open && replay.output.len() < DETACHED_OUTPUT;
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
            let room = (DETACHED_OUTPUT - replay.output.len()).min(buffer.len());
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
            && let Ok(Some(protective)) = hand_over(
                &successor,
                master,
                root.pid,
                root.pin.process(),
                root.exit,
                &replay,
                record,
                recovery,
                launch_directory,
                root.adopts_orphans(),
                history,
                root.conversation_reports.as_ref(),
            )
        {
            replay.protective = protective;
            return Some((successor, replay));
        }
    }
}

fn orphan_deadline(registered: bool, now: Instant) -> Option<Instant> {
    (!registered).then(|| now + ADOPTION_GRACE)
}

/// Gives a connecting successor the terminal, if it is this user's and asks
/// for it properly.
fn hand_over(
    successor: &UnixStream,
    master: RawFd,
    pid: libc::pid_t,
    root: &PinnedProcess,
    exit: Option<libc::c_int>,
    replay: &Replay,
    record: Option<&Record>,
    recovery: &mut Option<Recovery>,
    launch_directory: &LaunchDirectoryPin,
    adopts_orphans: bool,
    history: Option<&History>,
    conversation_reports: Option<&Endpoint>,
) -> io::Result<Option<bool>> {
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
    let (proposed, protective, history_version, accepts_reports) = match Some(request) {
        Some((
            Request::Inspect {
                proof,
                omit_history,
                archive_reference,
                history_version,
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
                        && !(history_version == HISTORY_VERSION && replay.has_history(history)),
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
                conversation_reports,
            },
            _,
        )) if protocol >= PROTOCOL => (
            proposed,
            record.is_some() && (protect_replay || replay.protective),
            history_version,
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
        if next.source.launch != current.source.launch
            || next.execution_recipe != current.execution_recipe
            || (next.source != current.source
                && !next.previous_sources.iter().any(|source| {
                    source.id == current.source.id
                        && source.launch == current.source.launch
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
    let replay_history = history_version == HISTORY_VERSION && replay.has_history(history);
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
    };
    // SAFETY: the caller owns this live master for the whole bounded send.
    let master = unsafe { std::os::fd::BorrowedFd::borrow_raw(master) };
    let mut rights = vec![master];
    rights.extend(RootPin::rights(root));
    rights.push(launch_directory.1.as_fd());
    if history_version == HISTORY_VERSION {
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
    if history_version != HISTORY_VERSION
        && let Some(history) = history
    {
        // A rollback daemon reads directly but does not publish read offsets.
        history.invalidate();
    }
    if proposed.is_some() {
        *recovery = proposed;
    }
    Ok(Some(protective))
}

/// Reads only the memory of a proven orphan holder; does not adopt or release it.
pub fn inspect(
    socket: &Path,
    expected: &Record,
    proof: &crate::model::HostSessionProof,
) -> Result<(Recovery, bool), String> {
    let (mut recovery, lost, _, archives_history) = inspect_replay(socket, expected, proof, false)?;
    if !archives_history {
        recovery.archived_history = recovery.legacy_history(expected)?.flatten();
    }
    Ok((recovery.with_history()?, lost))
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

fn prepare_registered_adoption(
    socket: &Path,
    record: &Record,
    recovery: Recovery,
) -> Result<Recovery, String> {
    let proof = recovery
        .source
        .continuity
        .live_proof()
        .ok_or("Adoption has no successor proof")?;
    let (mut current, _, _, archives_history) = inspect_replay(socket, record, &proof, false)?;
    if archives_history {
        return recovery.transfer_history_from(&current);
    }

    // The first transfer to a new daemon keeps a legacy holder's inline
    // history usable by an old rollback reader. Later transfers can keep
    // archived history because the issuing daemon understands this binding.
    let current_binding = current.legacy_history(record)?;
    let migrated = current_binding.is_some();
    current.archived_history = current_binding.flatten();
    let same_owner = current.source.continuity.live_proof().as_ref() == Some(&proof);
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
    let control =
        crate::daemon::holder_registry::connect(socket).map_err(|error| error.to_string())?;
    let peer = peer_credentials(&control).map_err(|error| error.to_string())?;
    if peer.uid != crate::daemon::current_uid()
        || i64::from(peer.pid) != i64::from(expected.holder.pid)
        || !expected.holder.is_current()
    {
        return Err("holder socket does not belong to the recorded process".into());
    }
    control
        .set_read_timeout(Some(HANDOVER_TIMEOUT))
        .map_err(|error| error.to_string())?;
    control
        .set_write_timeout(Some(HANDOVER_TIMEOUT))
        .map_err(|error| error.to_string())?;
    send(
        &control,
        &Request::Inspect {
            proof: proof.clone(),
            omit_history,
            archive_reference: true,
            history_version: HISTORY_VERSION,
        },
        &[],
    )
    .map_err(|error| error.to_string())?;
    let Some((
        Report::Inspected {
            record,
            recovery,
            screen_lost,
            protects_replay,
            archives_history,
        },
        descriptors,
    )) = receive::<Report>(&control).map_err(|error| error.to_string())?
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
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cancelled_holder_the_reaper_cannot_take_is_still_reaped() {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let reservation = crate::daemon::child_reaper::reserve().unwrap();
        super::reap_cancelled_holder(child, reservation);
        // An unreaped child stays in /proc as a zombie; a reaped one is gone.
        let stat = format!("/proc/{pid}/stat");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::path::Path::new(&stat).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled holder was left unreaped"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    use super::*;

    /// A pin of a child that has already been reaped.
    fn reaped_child_pin() -> PinnedChild {
        let mut child = Command::new("true").spawn().unwrap();
        let pin = PinnedChild::of(&child).unwrap();
        child.wait().unwrap();
        pin
    }

    #[test]
    fn failed_adoption_commit_acknowledgement_keeps_unconsumed_replay() {
        let (successor, holder) = UnixStream::pair().unwrap();
        send(&successor, &Request::CommitAdoption, &[]).unwrap();
        // The request remains queued after close. Darwin can still accept
        // writes after the peer only shuts down its read half.
        drop(successor);
        let body = serde_json::to_vec(&Request::CommitAdoption).unwrap();
        let mut frame = vec![0; 4 + body.len()];
        // SAFETY: the buffer is writable, the socket is live, and MSG_PEEK
        // leaves the queued request available to attend.
        let queued = unsafe {
            libc::recv(
                holder.as_raw_fd(),
                frame.as_mut_ptr().cast(),
                frame.len(),
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        assert_eq!(queued, frame.len() as isize);
        assert_eq!(frame[..4], (body.len() as u32).to_le_bytes());
        assert_eq!(frame[4..], body);
        let mut replay = Some(Replay {
            screen: "screen".into(),
            output: b"orphan-output".to_vec(),
            ..Replay::default()
        });
        let expected = replay.clone();
        // An already reaped root is never polled; its pin is ignored.
        let mut root = PtyRoot {
            pid: 0,
            pin: reaped_child_pin(),
            exit: Some(0),
            private_tmp: None,
            activity: None,
            orphans: None,
            conversation_reports: None,
        };
        let result = attend(&holder, &mut root, &mut None, &mut replay, None);
        assert!(matches!(result, Attendance::Lost));
        assert_eq!(replay, expected);

        let (successor, holder) = UnixStream::pair().unwrap();
        send(&successor, &Request::CommitAdoption, &[]).unwrap();
        send(&successor, &Request::Release, &[]).unwrap();
        let result = attend(&holder, &mut root, &mut None, &mut replay, None);
        assert!(matches!(result, Attendance::Release));
        assert!(matches!(
            receive::<Report>(&successor).unwrap(),
            Some((Report::AdoptionCommitted, _))
        ));
        assert!(replay.is_none());
    }

    #[test]
    fn registered_orphans_keep_live_and_completed_results_without_a_deadline() {
        let now = Instant::now();
        assert_eq!(orphan_deadline(false, now), Some(now + ADOPTION_GRACE));
        assert_eq!(orphan_deadline(true, now), None);
        assert_eq!(orphan_deadline(true, now + ADOPTION_GRACE * 100), None);
    }

    #[test]
    fn an_older_adopter_receives_only_the_original_terminal_descriptors() {
        let (successor, holder) = UnixStream::pair().unwrap();
        // Requests from before report custody do not have an opt-in field.
        send(
            &successor,
            &serde_json::json!({"Attach": {"protocol": PROTOCOL}}),
            &[],
        )
        .unwrap();
        let report_directory = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(report_directory.path()).unwrap();
        let mut command = command("true");
        let endpoint = Endpoint::bind_in(report_directory.path(), &mut command).unwrap();
        let directory = pin_launch_directory(&command).unwrap();
        let master = tempfile::tempfile().unwrap();
        let root = PinnedProcess::open(std::process::id()).unwrap();
        assert_eq!(
            hand_over(
                &holder,
                master.as_raw_fd(),
                std::process::id() as i32,
                &root,
                None,
                &Replay::default(),
                None,
                &mut None,
                &directory,
                false,
                None,
                Some(&endpoint),
            )
            .unwrap(),
            Some(false)
        );
        let (reply, rights) = receive::<Report>(&successor).unwrap().unwrap();
        assert!(matches!(
            reply,
            Report::Attached {
                report_token: None,
                ..
            }
        ));
        assert_eq!(rights.len(), 2 + usize::from(cfg!(target_os = "linux")));
    }

    #[test]
    fn an_adopter_that_stops_reading_cannot_hold_the_output_loop_forever() {
        let (successor, holder) = UnixStream::pair().unwrap();
        let limit: libc::c_int = 4096;
        // Keep the kernel buffer much smaller than the bounded replay frame.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    holder.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&limit as *const libc::c_int).cast(),
                    std::mem::size_of_val(&limit) as _,
                )
            },
            0
        );
        send(
            &successor,
            &Request::Attach {
                protocol: PROTOCOL,
                recovery: None,
                protect_replay: false,
                history_version: 0,
                conversation_reports: false,
            },
            &[],
        )
        .unwrap();
        let descriptor = tempfile::tempfile().unwrap();
        let root = PinnedProcess::open(std::process::id()).unwrap();
        let directory = pin_launch_directory(&command("true")).unwrap();
        let started = Instant::now();
        // The successor stays open and never reads, so only the deadline can
        // end the handover.
        let error = crate::test_timing::returns("the handover", move || {
            hand_over(
                &holder,
                descriptor.as_raw_fd(),
                1,
                &root,
                None,
                &Replay {
                    output: vec![b'x'; DETACHED_OUTPUT],
                    ..Replay::default()
                },
                None,
                &mut None,
                &directory,
                false,
                None,
                None,
            )
            .unwrap_err()
            .to_string()
        });
        assert_eq!(error, "descriptor frame deadline expired");
        assert!(started.elapsed() >= HANDOVER_TIMEOUT);
        drop(successor);
    }

    fn command(script: &str) -> CommandBuilder {
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", script]);
        command.cwd("/");
        command
    }

    fn size() -> PtySize {
        PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    fn read_until(master: &PtyMaster, needle: &str) -> String {
        let mut file = File::from(master.duplicate().unwrap());
        let mut output = Vec::new();
        let mut buffer = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(5);
        while !String::from_utf8_lossy(&output).contains(needle) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "did not receive {needle:?}: {}",
                String::from_utf8_lossy(&output)
            );
            let mut ready = libc::pollfd {
                fd: file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // Bound test fixture waits even when a shell defers its signal trap.
            let polled = unsafe {
                libc::poll(
                    &mut ready,
                    1,
                    remaining.as_millis().min(i32::MAX as u128) as i32,
                )
            };
            if polled == 0 {
                continue;
            }
            if polled < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll fixture: {}", io::Error::last_os_error());
            }
            match file.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => output.extend_from_slice(&buffer[..read]),
            }
        }
        String::from_utf8_lossy(&output).into_owned()
    }

    fn holder_pid(held: &Held) -> u32 {
        held.holder.process.as_ref().unwrap().child.id()
    }

    #[cfg(target_os = "linux")]
    fn alive(pid: libc::pid_t) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                let state = stat
                    .rsplit_once(')')?
                    .1
                    .split_whitespace()
                    .next()?
                    .to_owned();
                Some(state != "Z" && state != "X")
            })
            .unwrap_or(false)
    }

    #[cfg(target_os = "macos")]
    fn alive(pid: libc::pid_t) -> bool {
        match PinnedProcess::open(pid as u32) {
            Ok(pin) => !pin.exited().unwrap(),
            Err(error)
                if error.raw_os_error() == Some(libc::ESRCH)
                    || error.kind() == io::ErrorKind::NotFound =>
            {
                false
            }
            Err(error) => panic!("cannot observe process {pid}: {error}"),
        }
    }

    fn wait_gone(pid: libc::pid_t) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) {
            assert!(
                Instant::now() < deadline,
                "process {pid} outlived its terminal"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_message_carries_its_descriptors() {
        let (left, right) = UnixStream::pair().unwrap();
        let (read, write) = std::io::pipe().unwrap();
        send(
            &left,
            &Report::Started {
                protocol: PROTOCOL,
                pid: 7,
                launch_directory: None,
                root_started: None,
                adopts_orphans: false,
                report_token: None,
            },
            &[write.as_raw_fd()],
        )
        .unwrap();
        send(&left, &Report::Exited { wait_status: 3 }, &[]).unwrap();
        drop(write);

        let (report, descriptors) = receive::<Report>(&right).unwrap().unwrap();
        assert!(matches!(report, Report::Started { pid: 7, .. }));
        let [passed]: [OwnedFd; 1] = descriptors.try_into().unwrap();
        let mut passed = std::io::PipeWriter::from(passed);
        std::io::Write::write_all(&mut passed, b"through").unwrap();
        drop(passed);
        let mut text = String::new();
        (&read).read_to_string(&mut text).unwrap();
        assert_eq!(text, "through");

        let (report, descriptors) = receive::<Report>(&right).unwrap().unwrap();
        assert!(matches!(report, Report::Exited { wait_status: 3 }));
        assert!(descriptors.is_empty());
        drop(left);
        assert!(receive::<Report>(&right).unwrap().is_none());
    }

    #[test]
    fn pinned_directory_before_launch_survives_replacement_for_relative_program_and_path() {
        const CHILD: &str = "CAGENTS_PINNED_DIRECTORY_CASE";
        const PRESENCE: &str = "CAGENTS_PINNED_DIRECTORY_AUTH_PRESENT";
        if std::env::var_os(CHILD).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let stdout_path = directory.path().join("stdout.log");
            let stderr_path = directory.path().join("stderr.log");
            let present = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "terminal::worker::holder::tests::pinned_directory_before_launch_survives_replacement_for_relative_program_and_path", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1").env(PRESENCE, present.to_string())
                .stdin(Stdio::null())
                .stdout(File::create(&stdout_path).unwrap())
                .stderr(File::create(&stderr_path).unwrap()).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    break child.wait().unwrap();
                }
                thread::sleep(Duration::from_millis(10));
            };
            let stdout = std::fs::read_to_string(&stdout_path).unwrap();
            let stderr = std::fs::read_to_string(&stderr_path).unwrap();
            print!("{stdout}");
            eprint!("{stderr}");
            if !status.success() {
                eprintln!("saved exact child logs: {}", directory.keep().display());
            }
            assert!(status.success(), "isolated pinned launch control failed");
            return;
        }
        assert_eq!(
            std::env::var(PRESENCE).unwrap(),
            std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
                .is_some()
                .to_string()
        );
        let original_cwd = File::open(".").unwrap();
        for relative_path in [false, true] {
            use std::os::unix::fs::PermissionsExt;
            let directory = tempfile::tempdir().unwrap();
            let original = directory.path().join("launch");
            let moved = directory.path().join("moved");
            std::fs::create_dir_all(original.join("bin")).unwrap();
            std::fs::write(original.join("payload"), "ORIGINAL_PAYLOAD\n").unwrap();
            let program = original.join("bin/probe");
            #[cfg(target_os = "linux")]
            let stat = "/usr/bin/stat -Lc 'PIN_ID:%d:%i' .";
            #[cfg(target_os = "macos")]
            let stat = "/usr/bin/stat -f 'PIN_ID:%d:%i' .";
            std::fs::write(
                &program,
                format!("#!/bin/sh\n{{ {stat}; /bin/cat payload; }} > observed\n"),
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut command = CommandBuilder::new(if relative_path {
                "probe"
            } else {
                "./bin/probe"
            });
            command.cwd(&original);
            command.env("PATH", "bin:/usr/bin:/bin");
            let pin = pin_launch_directory(&command).unwrap();
            std::fs::rename(&original, &moved).unwrap();
            std::fs::create_dir_all(original.join("bin")).unwrap();
            std::fs::write(original.join("payload"), "REPLACEMENT_PAYLOAD\n").unwrap();
            std::fs::write(
                original.join("bin/probe"),
                "#!/bin/sh\nprintf 'REPLACEMENT_EXEC\\n'\n",
            )
            .unwrap();
            std::fs::set_permissions(
                original.join("bin/probe"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            // This is a dedicated exact self-exec case; never a UI/daemon cwd.
            enter_launch_directory(&mut command, &pin).unwrap();
            let (parked, mut child, _master) =
                launch::ParkedRoot::prepare(command, size()).unwrap();
            parked
                .start(None, Instant::now() + START_TIMEOUT)
                .unwrap()
                .unwrap();
            assert!(child.wait().unwrap().success());
            let output = std::fs::read_to_string(moved.join("observed")).unwrap();
            assert!(
                output.contains(&format!("PIN_ID:{}:{}", pin.0.device, pin.0.inode)),
                "{output}"
            );
            assert!(output.contains("ORIGINAL_PAYLOAD"), "{output}");
            assert!(!output.contains("REPLACEMENT"), "{output}");
            assert_eq!(
                crate::agent_execution::DirectoryIdentity::from_metadata(
                    &pin.1.metadata().unwrap()
                ),
                pin.0
            );
            assert_eq!(unsafe { libc::fchdir(original_cwd.as_raw_fd()) }, 0);
        }
    }

    #[test]
    fn terminal_holder_spawns_in_the_directory_passed_by_host() {
        let directory = tempfile::tempdir().unwrap();
        let requested = directory.path().join("requested");
        let original = directory.path().join("original");
        std::fs::create_dir(&requested).unwrap();
        let mut command = command("echo started > launch-marker; echo ready; read line");
        command.cwd(&requested);
        let (identity, approved) = pin_launch_directory(&command).unwrap();
        std::fs::rename(&requested, &original).unwrap();
        std::fs::create_dir(&requested).unwrap();

        let (exits, _exited) = crossbeam_channel::bounded(1);
        let held = spawn_recoverable(command, size(), exits, None, false, Some(approved)).unwrap();
        read_until(&held.master, "ready");
        assert_eq!(held.launch_directory.as_ref().unwrap().0, identity);
        assert!(original.join("launch-marker").is_file());
        assert!(!requested.join("launch-marker").exists());
    }

    #[test]
    fn adopted_terminal_transfers_the_same_original_launch_directory_and_child() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("launch");
        let moved = directory.path().join("moved");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("payload"), "ORIGINAL_PAYLOAD\n").unwrap();
        #[cfg(target_os = "linux")]
        let stat = "/usr/bin/stat -Lc 'PIN_ID:%d:%i' .";
        #[cfg(target_os = "macos")]
        let stat = "/usr/bin/stat -f 'PIN_ID:%d:%i' .";
        let mut command = command(&format!(
            "echo started >> launches; {stat}; echo ready; read line; /bin/cat payload; echo PIN_DONE"
        ));
        command.cwd(&original);
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut held = spawn(command, size(), exits).unwrap();
        let pin = held.launch_directory.as_ref().unwrap().clone();
        let child = registry::Process::read(held.child.pid()).unwrap();
        let holder = registry::Process::read(holder_pid(&held) as i32).unwrap();
        assert!(
            read_until(&held.master, "ready")
                .contains(&format!("PIN_ID:{}:{}", pin.0.device, pin.0.inode))
        );
        std::fs::rename(&original, &moved).unwrap();
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("payload"), "REPLACEMENT_PAYLOAD\n").unwrap();
        let socket = directory.path().join("holder.sock");
        held.holder
            .detach(&socket, b"original screen", None)
            .unwrap();
        drop(held);
        let (exits, exited) = crossbeam_channel::bounded(1);
        let adopted = adopt(&socket, exits).unwrap();
        assert_eq!(
            registry::Process::read(adopted.held.child.pid()).unwrap(),
            child
        );
        let peer = peer_credentials(&adopted.held.holder.control).unwrap();
        assert_eq!(registry::Process::read(peer.pid as i32).unwrap(), holder);
        let adopted_pin = adopted.held.launch_directory.as_ref().unwrap();
        assert_eq!(adopted_pin.0, pin.0);
        assert_eq!(
            crate::agent_execution::DirectoryIdentity::from_metadata(
                &adopted_pin.1.metadata().unwrap()
            ),
            pin.0
        );
        assert_ne!(
            crate::agent_execution::DirectoryIdentity::from_metadata(
                &std::fs::metadata(&original).unwrap()
            ),
            pin.0
        );
        assert_ne!(
            unsafe { libc::fcntl(adopted_pin.1.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let mut writer = File::from(adopted.held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"continue\n").unwrap();
        let output = read_until(&adopted.held.master, "PIN_DONE");
        assert!(output.contains("ORIGINAL_PAYLOAD"), "{output}");
        assert!(!output.contains("REPLACEMENT_PAYLOAD"));
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            0
        );
        drop(adopted);
        assert_eq!(
            std::fs::read_to_string(moved.join("launches")).unwrap(),
            "started\n"
        );
        assert_eq!(
            crate::agent_execution::DirectoryIdentity::from_metadata(&pin.1.metadata().unwrap()),
            pin.0
        );
    }

    #[test]
    fn anonymous_malformed_pin_refusal_never_releases_the_original() {
        const CHILD: &str = "CAGENTS_ANONYMOUS_PIN_REFUSAL_CASE";
        const PRESENCE: &str = "CAGENTS_ANONYMOUS_PIN_REFUSAL_AUTH_PRESENT";
        if std::env::var_os(CHILD).is_none() {
            // A pre-fix refusal could signal the socket peer. Keep that peer
            // in an exact self-exec child, never the parent test process.
            let directory = tempfile::tempdir().unwrap();
            let stdout_path = directory.path().join("stdout.log");
            let stderr_path = directory.path().join("stderr.log");
            let present = std::env::var_os(crate::agent_execution::AUTHORITY_ENV).is_some();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "terminal::worker::holder::tests::anonymous_malformed_pin_refusal_never_releases_the_original", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1").env(PRESENCE, present.to_string())
                .stdin(Stdio::null())
                .stdout(File::create(&stdout_path).unwrap())
                .stderr(File::create(&stderr_path).unwrap()).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    break child.wait().unwrap();
                }
                thread::sleep(Duration::from_millis(10));
            };
            let stdout = std::fs::read_to_string(&stdout_path).unwrap();
            let stderr = std::fs::read_to_string(&stderr_path).unwrap();
            print!("{stdout}");
            eprint!("{stderr}");
            if !status.success() {
                eprintln!("saved exact child logs: {}", directory.keep().display());
            }
            assert!(status.success(), "anonymous pin refusal control failed");
            return;
        }
        assert_eq!(
            std::env::var(PRESENCE).unwrap(),
            std::env::var_os(crate::agent_execution::AUTHORITY_ENV)
                .is_some()
                .to_string()
        );
        let directory = tempfile::tempdir().unwrap();
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(
            command("echo ready; read line; echo ORIGINAL_SURVIVED"),
            size(),
            exits,
        )
        .unwrap();
        assert!(read_until(&held.master, "ready").contains("ready"));
        let original_pid = held.child.pid();
        let master = held.master.duplicate().unwrap();
        let root = held.child.duplicate_pin().unwrap();
        let invalid_directory = tempfile::tempfile().unwrap();
        let expected = pin_launch_directory(&command("true")).unwrap().0;
        let socket = directory.path().join("anonymous.sock");
        let listener = crate::descriptor::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (control, _) = crate::descriptor::accept(&listener).unwrap();
            control
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (request, rights) = receive::<Request>(&control).unwrap().unwrap();
            assert!(matches!(
                request,
                Request::Attach {
                    protocol: PROTOCOL,
                    recovery: None,
                    ..
                }
            ));
            assert!(rights.is_empty());
            crate::descriptor_frame::send_json_with_fds_until(
                &control,
                &Report::Attached {
                    protocol: PROTOCOL,
                    pid: original_pid,
                    exited: None,
                    screen: String::new(),
                    output: String::new(),
                    screen_lost: false,
                    replay_history: false,
                    launch_directory: Some(expected),
                    root_started: RootPin::started(&root),
                    adopts_orphans: false,
                    report_token: None,
                },
                &[master.as_fd()]
                    .into_iter()
                    .chain(RootPin::rights(&root))
                    .chain([invalid_directory.as_fd()])
                    .collect::<Vec<_>>(),
                Instant::now() + Duration::from_secs(5),
                MAX_FRAME as usize,
                3,
                crate::descriptor_frame::FrameByteOrder::LittleEndian,
            )
            .unwrap();
            // EOF proves the refused setup dropped the connection without
            // sending Release/ReleaseProved or any other control request.
            assert!(receive::<Request>(&control).unwrap().is_none());
        });
        let (refused_exits, _refused_exited) = crossbeam_channel::bounded(1);
        let error = match adopt(&socket, refused_exits) {
            Ok(_) => panic!("regular file accepted as a launch directory"),
            Err(error) => error,
        };
        assert!(error.contains("launch directory"), "{error}");
        server.join().unwrap();
        assert!(alive(original_pid));
        assert!(!held.child.exited_within(Duration::ZERO).unwrap());
        let mut input = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut input, b"continue\n").unwrap();
        assert!(read_until(&held.master, "ORIGINAL_SURVIVED").contains("ORIGINAL_SURVIVED"));
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            0
        );
        drop(held);
    }

    #[test]
    fn legacy_and_malformed_launch_directory_descriptors_never_become_provenance() {
        let directory = tempfile::tempdir().unwrap();
        let file = File::open(directory.path()).unwrap();
        let identity =
            crate::agent_execution::DirectoryIdentity::from_metadata(&file.metadata().unwrap());
        // The root is this test process, whose pin Linux sends as a pidfd.
        let root = PinnedProcess::open(std::process::id()).unwrap();
        let decode = |protocol, identity, descriptors| {
            decode_held_descriptors(
                protocol,
                std::process::id() as libc::pid_t,
                RootPin::started(&root),
                identity,
                descriptors,
            )
        };
        let fds = |with_directory: bool| {
            let mut descriptors = vec![OwnedFd::from(tempfile::tempfile().unwrap())];
            descriptors.extend(
                RootPin::rights(&root)
                    .into_iter()
                    .map(|right| right.try_clone_to_owned().unwrap()),
            );
            if with_directory {
                descriptors.push(OwnedFd::from(file.try_clone().unwrap()));
            }
            descriptors
        };
        for protocol in 2..=4 {
            assert!(decode(protocol, None, fds(false)).unwrap().2.is_none());
            assert!(decode(protocol, Some(identity), fds(true)).is_err());
        }
        for unsupported in [0, 1, 6] {
            assert!(decode(unsupported, Some(identity), fds(true)).is_err());
        }
        assert!(decode(5, None, fds(true)).is_err());
        assert!(decode(5, Some(identity), fds(false)).is_err());
        let wrong = crate::agent_execution::DirectoryIdentity {
            inode: identity.inode.wrapping_add(1),
            ..identity
        };
        assert!(decode(5, Some(wrong), fds(true)).is_err());
        let mut regular = fds(false);
        regular.push(OwnedFd::from(tempfile::tempfile().unwrap()));
        assert!(decode(5, Some(identity), regular).is_err());
        assert_eq!(
            decode(5, Some(identity), fds(true)).unwrap().2.unwrap().0,
            identity
        );
        let not_cloexec = File::open(directory.path()).unwrap();
        assert_eq!(
            unsafe { libc::fcntl(not_cloexec.as_raw_fd(), libc::F_SETFD, 0) },
            0
        );
        assert!(checked_launch_directory(identity, Arc::new(not_cloexec)).is_err());
    }

    #[test]
    fn an_invalid_explicit_launch_directory_refuses_before_any_root_starts() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("started");
        for cwd in [
            directory.path().join("missing"),
            directory.path().join("regular"),
        ] {
            if cwd.ends_with("regular") {
                std::fs::write(&cwd, b"not a directory").unwrap();
            }
            let mut command = command(r#"printf started > "$PIN_STARTED""#);
            command.env("PIN_STARTED", &marker);
            command.cwd(&cwd);
            let (exits, _exited) = crossbeam_channel::bounded(1);
            let error = match spawn(command, size(), exits) {
                Ok(_) => panic!("invalid cwd launched a root"),
                Err(error) => error,
            };
            assert!(error.contains("pin terminal launch directory"), "{error}");
            assert!(!marker.exists());
        }
        // Truly absent cwd retains portable-pty's selected HOME fallback.
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "stty -echo; echo HOME_PIN_READY; read line"]);
        command.env("HOME", directory.path());
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(command, size(), exits).unwrap();
        assert_eq!(
            held.launch_directory.as_ref().unwrap().0,
            crate::agent_execution::DirectoryIdentity::from_metadata(
                &std::fs::metadata(directory.path()).unwrap()
            )
        );
        read_until(&held.master, "HOME_PIN_READY");
        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"\n").unwrap();
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            0
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_exact_pty_foreground_group_can_differ_from_its_root() {
        let mut fixture = CommandBuilder::new("/bin/bash");
        fixture.args([
            "-c",
            r#"set -m; /bin/bash -c 'printf "job:%d ready\n" "$$"; IFS= read -r line'; printf "job-finished\n""#,
        ]);
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(fixture, size(), exits).unwrap();
        let output = read_until(&held.master, " ready");
        let job = output
            .lines()
            .find_map(|line| line.strip_prefix("job:")?.strip_suffix(" ready"))
            .unwrap()
            .parse::<libc::pid_t>()
            .unwrap();
        assert_ne!(job, held.child.pid());
        assert_eq!(held.child.foreground_group(&held.master), Some(job));

        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"\n").unwrap();
        assert!(read_until(&held.master, "job-finished").contains("job-finished"));
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            0
        );
    }

    #[test]
    fn a_held_root_runs_on_the_passed_pty_and_reports_its_exit() {
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(
            command("stty -echo; stty size; read line; exit 7"),
            size(),
            exits,
        )
        .unwrap();
        assert!(held.child.unreaped());
        crate::daemon::process_scope::test_support::assert_separate(
            holder_pid(&held),
            held.child.pid() as u32,
        );
        assert!(read_until(&held.master, "24 80").contains("24 80"));

        held.master
            .resize(PtySize {
                rows: 30,
                cols: 100,
                ..size()
            })
            .unwrap();
        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"\n").unwrap();

        let status = exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.exit_code(), 7);
        assert!(!held.child.unreaped());
    }

    #[test]
    fn crash_redraw_notifies_the_live_foreground_without_changing_dimensions() {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let held = spawn(
            command("trap 'echo redraw; stty size' WINCH; echo ready; while :; do read line; done"),
            size(),
            exits,
        )
        .unwrap();
        read_until(&held.master, "ready");
        held.master.request_redraw().unwrap();
        // Some shells defer traps while their read builtin waits for a whole
        // line. Release that wait; only SIGWINCH can print the redraw marker.
        let mut input = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut input, b"\n").unwrap();
        let output = read_until(&held.master, "24 80");
        assert!(output.contains("redraw"));
        let mut actual: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(held.master.as_raw_fd(), libc::TIOCGWINSZ, &mut actual) },
            0
        );
        assert_eq!(
            (
                actual.ws_col,
                actual.ws_row,
                actual.ws_xpixel,
                actual.ws_ypixel
            ),
            (
                size().cols,
                size().rows,
                size().pixel_width,
                size().pixel_height
            )
        );
    }

    #[test]
    fn the_root_leads_its_own_session_apart_from_its_holder() {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let held = spawn(command("read line"), size(), exits).unwrap();
        #[cfg(target_os = "linux")]
        let session = |pid: u32| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
            let fields: Vec<_> = stat
                .rsplit_once(')')
                .unwrap()
                .1
                .split_whitespace()
                .collect();
            (
                fields[1].parse::<i32>().unwrap(),
                fields[3].parse::<i32>().unwrap(),
            )
        };
        #[cfg(target_os = "macos")]
        let session = |pid: u32| {
            let record = crate::process::table::record(pid as libc::pid_t).unwrap();
            (record.bsd.pbsi_ppid as libc::pid_t, record.session.unwrap())
        };
        let holder = holder_pid(&held);
        let (holder_parent, holder_session) = session(holder);
        assert_eq!(holder_parent, std::process::id() as i32);
        assert_eq!(holder_session, holder as i32);
        let root = held.child.pid();
        let (root_parent, root_session) = session(root as u32);
        assert_eq!(root_parent, holder as i32);
        assert_eq!(root_session, root);
    }

    #[test]
    fn same_parent_detach_adopt_close_reaps_the_original_holder_without_other_waits() {
        let reaper = crate::daemon::child_reaper::TestService::new(1);
        let directory = tempfile::tempdir().unwrap();
        struct Unrelated(Child);
        impl Drop for Unrelated {
            fn drop(&mut self) {
                if !matches!(self.0.try_wait(), Ok(Some(_))) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }
        let mut unrelated = Unrelated(
            Command::new("/bin/sh")
                .args(["-c", "exit 23"])
                .spawn()
                .unwrap(),
        );
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut terminal = command("printf '%s' \"$TMPDIR\" > \"$1\"; echo ready; read line");
        let observed_tmp = directory.path().join("tmp-path");
        terminal.args([std::ffi::OsStr::new("fixture"), observed_tmp.as_os_str()]);
        terminal.env("XDG_RUNTIME_DIR", directory.path());
        terminal.env("TMPDIR", directory.path());
        let mut held = spawn_reserved(
            terminal,
            size(),
            exits,
            None,
            true,
            None,
            reaper.reserve().unwrap(),
        )
        .unwrap();
        read_until(&held.master, "ready");
        let private_tmp = PathBuf::from(std::fs::read_to_string(observed_tmp).unwrap());
        assert!(private_tmp.is_dir());
        let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
        let root = registry::Process::read(held.child.pid()).unwrap();
        assert_eq!(reaper.free(), 0);
        let socket = directory.path().join("custody.sock");
        held.holder.detach(&socket, b"screen", None).unwrap();
        drop(held);
        assert!(owner.is_current());
        assert!(root.is_current());
        assert!(private_tmp.is_dir(), "the detached root still uses TMPDIR");
        assert_eq!(reaper.retained_custody_error(), None);
        assert_eq!(
            reaper.free(),
            0,
            "live original child still owns its spawn credit"
        );
        let (exits, exited) = crossbeam_channel::bounded(1);
        let adopted = adopt(&socket, exits).unwrap().held;
        assert!(
            adopted.holder.process.is_none(),
            "adoption must not invent original wait authority"
        );
        assert_eq!(adopted.child.pid(), root.pid);
        assert!(private_tmp.is_dir(), "the adopted root still uses TMPDIR");
        adopted.child.kill().unwrap();
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        // Reaping proves the original child status. Linux reclamation also
        // needs a stable global census and is covered in codex_temp tests.
        #[cfg(target_os = "macos")]
        assert!(
            private_tmp.is_dir(),
            "Darwin retains potentially occupied directories"
        );
        drop(adopted);
        reaper.await_free(1);
        assert!(
            !owner.is_current(),
            "same-parent holder was observed but not reaped"
        );
        assert!(
            !root.is_current(),
            "the terminal holder did not reap its own root"
        );
        assert_eq!(
            unrelated.0.wait().unwrap().code(),
            Some(23),
            "another owner's child status was consumed"
        );
    }

    #[test]
    fn detached_holder_transfer_failure_preserves_custody_until_explicit_exact_retry() {
        let reaper = crate::daemon::child_reaper::TestService::new(1);
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut held = spawn_reserved(
            command("echo ready; read line"),
            size(),
            exits,
            None,
            false,
            None,
            reaper.reserve().unwrap(),
        )
        .unwrap();
        read_until(&held.master, "ready");
        let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
        let root = registry::Process::read(held.child.pid()).unwrap();
        let socket = directory.path().join("retry.sock");
        held.holder.detach(&socket, b"screen", None).unwrap();
        reaper.fail_wake(true);
        drop(held);
        assert!(reaper.is_suspended(owner.pid as u32));
        assert!(
            reaper
                .retained_custody_error()
                .unwrap()
                .contains("injected")
        );
        assert_eq!(reaper.free(), 0);
        assert!(
            reaper.reserve().is_err(),
            "failed handoff must not release admission credit"
        );
        assert!(owner.is_current() && root.is_current());
        // The failure preserves the helper without signalling it. A real
        // successor can still use its socket, close its root, and release it.
        let (exits, exited) = crossbeam_channel::bounded(1);
        let adopted = adopt(&socket, exits).unwrap().held;
        assert!(adopted.holder.process.is_none());
        let exact_exit = adopted
            .holder
            .original_process_descriptor()
            .unwrap()
            .unwrap();
        adopted.child.kill().unwrap();
        exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        drop(adopted);
        assert!(exact_exit.wait_for_exit(Duration::from_secs(5)).unwrap());
        assert!(
            owner.is_current(),
            "suspended service must not silently reap before recovery"
        );
        assert!(reaper.is_suspended(owner.pid as u32));
        reaper.fail_wake(false);
        let retry = reaper.retry_preserved().unwrap();
        assert_eq!((retry.rearmed, retry.retained), (1, 0));
        assert_eq!(reaper.retained_custody_error(), None);
        reaper.await_free(1);
        assert!(!owner.is_current() && !root.is_current());
        assert!(reaper.reserve().is_ok());
    }

    #[test]
    fn failed_terminal_holder_spawn_returns_its_preallocated_child_credit() {
        let reaper = crate::daemon::child_reaper::TestService::new(1);
        let directory = tempfile::tempdir().unwrap();
        let reservation = reaper.reserve().unwrap();
        assert_eq!(reaper.free(), 0);
        let result = spawn_original(
            &mut Command::new(directory.path().join("missing-holder")),
            reservation,
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound));
        assert_eq!(reaper.free(), 1);
        assert!(reaper.reserve().is_ok());
    }

    #[test]
    fn normal_terminal_holder_close_returns_its_original_child_credit() {
        let reaper = crate::daemon::child_reaper::TestService::new(1);
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn_reserved(
            command("echo ready; read line"),
            size(),
            exits,
            None,
            false,
            None,
            reaper.reserve().unwrap(),
        )
        .unwrap();
        read_until(&held.master, "ready");
        let owner = registry::Process::read(holder_pid(&held) as i32).unwrap();
        let root = registry::Process::read(held.child.pid()).unwrap();
        assert_eq!(reaper.free(), 0);
        // Normal worker shutdown waits for the holder's post-reap root report
        // before releasing the holder. Raw Held drop only promises a hangup.
        let root_identity = super::super::RootIdentity::capture(root.pid, None, None).unwrap();
        super::super::shutdown_child_exit(
            &held.child,
            Some(&root_identity),
            &exited,
            false,
            super::super::ShutdownBudget::PATIENT,
        )
        .expect("normal shutdown must confirm the exact root was reaped");
        assert!(!held.child.unreaped());
        assert_eq!(
            reaper.free(),
            0,
            "the original holder still owns its credit"
        );
        drop(held);
        assert_eq!(reaper.free(), 1);
        assert!(!owner.is_current());
        crate::test_timing::eventually("the normal holder close to end its root", || {
            !root.is_current()
        });
    }

    #[test]
    fn releasing_a_holder_hangs_up_its_terminal() {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let Held {
            master,
            child,
            holder,
            ..
        } = spawn(command("while :; do sleep 1; done"), size(), exits).unwrap();
        let root = child.pid();
        let holder_pid = holder.process.as_ref().unwrap().child.id() as libc::pid_t;
        // The terminal hangs up once its last master closes.
        drop(master);
        drop(holder);
        assert!(!alive(holder_pid));
        wait_gone(root);
    }

    #[test]
    fn a_holder_whose_daemon_vanishes_releases_itself() {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let Held {
            master,
            child,
            mut holder,
            ..
        } = spawn(command("while :; do sleep 1; done"), size(), exits).unwrap();
        let root = child.pid();
        let mut process = holder.process.take().unwrap();
        // A daemon that dies sends nothing; its descriptors simply close.
        drop(master);
        let _ = holder.control.shutdown(std::net::Shutdown::Both);
        drop(holder);
        let status = process.child.wait().unwrap();
        assert_eq!(status.code(), Some(0));
        wait_gone(root);
    }

    #[test]
    fn registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root() {
        const CHILD: &str = "CAGENTS_HOLDER_CRASH_FIXTURE";
        const COORDINATOR: &str = "CAGENTS_HOLDER_CRASH_COORDINATOR";
        if std::env::var_os(CHILD).is_none() && std::env::var_os(COORDINATOR).is_none() {
            // Receipt validation deliberately discovers the caller's runtime
            // and actual exclusive lease. Isolate the whole coordinator rather
            // than changing process-global environment in a parallel test.
            let directory = tempfile::Builder::new()
                .prefix("cagents-holder-close-long-runtime-xxxxxxxxxx-")
                .tempdir_in("/var/tmp")
                .unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "terminal::worker::holder::tests::registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root", "--nocapture"])
                .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", directory.path())
                .env("XDG_RUNTIME_DIR", directory.path()).env(COORDINATOR, directory.path())
                .status().unwrap();
            assert!(
                status.success(),
                "isolated holder coordinator failed: {status}"
            );
            return;
        }
        if let Some(ready) = std::env::var_os(CHILD) {
            let proof = crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new(uuid::Uuid::new_v4().to_string()),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: crate::model::HostIncarnation::new(
                    uuid::Uuid::new_v4().to_string(),
                ),
            };
            let paths = crate::daemon::RuntimePaths::discover().unwrap();
            let recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
            let source = crate::model::TerminalSession {
                id: crate::model::TerminalId::new(),
                launch: recipe,
                owned_codex_listener: None,
                recovery_origin: None,
                predecessor: None,
                transcript_path: None,
                resume_hint: None,
                continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                    host_session_id: proof.host_session_id.clone(),
                    boot_id: proof.boot_id.clone(),
                    host_incarnation: proof.host_incarnation.clone(),
                },
            };
            let recovery = Recovery {
                source,
                previous_sources: Vec::new(),
                relaunches: Vec::new(),
                options: crate::terminal::TerminalSpawnOptions::default(),
                execution_environment: None,
                execution_recipe: None,
                archived_history: None,
            };
            let (exits, _exited) = crossbeam_channel::bounded(1);
            assert!(
                spawn_recoverable(
                    command("exit 0"),
                    size(),
                    exits,
                    Some(recovery.clone()),
                    false,
                    None,
                )
                .is_err(),
                "a complete proof without the daemon lease cannot register a holder"
            );
            let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
            let (exits, _exited) = crossbeam_channel::bounded(1);
            let mut command = command(
                "echo ready; while read line; do if [ \"$line\" = finish ]; then echo completed-result; exit 7; fi; echo still-running:$line; done",
            );
            command.env(REPORTER_ENV, std::env::current_exe().unwrap());
            let held =
                spawn_recoverable(command, size(), exits, Some(recovery), false, None).unwrap();
            assert!(held.conversation_reports.is_some());
            read_until(&held.master, "ready");
            crate::daemon::process_scope::test_support::assert_separate(
                holder_pid(&held),
                held.child.pid() as u32,
            );
            held.master
                .resize(PtySize {
                    cols: 120,
                    rows: 40,
                    ..size()
                })
                .unwrap();
            std::fs::write(ready, "ready").unwrap();
            loop {
                thread::park();
            }
        }

        struct Cleanup {
            daemon: Child,
            holder: Option<PinnedProcess>,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = self.daemon.kill();
                let _ = self.daemon.wait();
                if let Some(holder) = &self.holder {
                    let _ = holder.signal(libc::SIGKILL);
                }
            }
        }
        let directory = PathBuf::from(std::env::var_os(COORDINATOR).expect("isolated coordinator"));
        let ready = directory.as_path().join("ready");
        let daemon = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "terminal::worker::holder::tests::registered_holder_survives_sigkill_and_repeated_adoption_without_restarting_root", "--nocapture"])
            .env_clear().env("PATH", "/usr/bin:/bin").env("HOME", directory.as_path())
            .env("XDG_RUNTIME_DIR", directory.as_path()).env(CHILD, &ready)
            .spawn().unwrap();
        let mut cleanup = Cleanup {
            daemon,
            holder: None,
        };
        // The fixture starts two holders, one for the deliberate refusal.
        let deadline = Instant::now() + START_TIMEOUT * 2;
        while !ready.exists() {
            assert!(
                cleanup.daemon.try_wait().unwrap().is_none(),
                "fixture exited before acknowledgement"
            );
            assert!(
                Instant::now() < deadline,
                "fixture did not acknowledge its session"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let holders = directory
            .as_path()
            .join(crate::instance::runtime_subdirectory())
            .join("holders");
        let boot = crate::daemon::read_boot_id().unwrap();
        let records = registry::discover(&holders, &boot).unwrap();
        assert_eq!(
            records.len(),
            1,
            "discovery must exist before startup is acknowledged"
        );
        let record = records[0].clone();
        cleanup.holder = Some(PinnedProcess::open(record.holder.pid as u32).unwrap());
        cleanup.daemon.kill().unwrap();
        cleanup.daemon.wait().unwrap();
        assert!(record.holder.is_current());
        assert!(record.root.is_current());
        let runtime = directory
            .as_path()
            .join(crate::instance::runtime_subdirectory());
        let paths = crate::daemon::RuntimePaths {
            directory: runtime.clone(),
            socket: runtime.join(crate::terminal::ipc::SOCKET_FILE_NAME),
            lock: runtime.join("cagentsd.lock"),
        };
        let replacement = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("replacement"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("replacement"),
        };
        let socket = registry::socket(&holders, record.terminal);
        assert!(
            inspect(&socket, &record, &replacement).is_err(),
            "same uid without the daemon lease is not adoption authority"
        );
        let lease = crate::daemon::HostLease::acquire(&paths, &replacement).unwrap();
        let mut reused = record.clone();
        reused.holder.start += 1;
        assert!(
            inspect(&socket, &reused, &replacement).is_err(),
            "a reused PID is not the recorded holder"
        );
        let (mut recovery, screen_lost) = inspect(&socket, &record, &replacement).unwrap();
        assert_eq!(screen_lost, cfg!(not(target_os = "linux")));
        assert_eq!((recovery.options.columns, recovery.options.rows), (120, 40));
        let original = recovery.source.clone();
        recovery.previous_sources.push(original.clone());
        recovery.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new("replacement"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("replacement"),
        };
        let mut changed = recovery.clone();
        changed.source.launch.arguments.push("different".into());
        let (exits, _exited) = crossbeam_channel::bounded(1);
        assert!(adopt_recoverable(&socket, exits, Some(changed)).is_err());
        assert!(
            record.root.is_current(),
            "refusing a changed launch must not release the holder"
        );
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let adopted = adopt_recoverable(&socket, exits, Some(recovery.clone())).unwrap();
        assert_eq!(adopted.held.child.pid(), record.root.pid);
        assert!(adopted.held.conversation_reports.is_some());
        assert_eq!(adopted.replay_history, cfg!(target_os = "linux"));
        if let Some(history) = &adopted.held.history {
            // The direct PTY reads below stand in for an unrecorded reader.
            history.invalidate();
        }
        let Held {
            master,
            child,
            mut holder,
            ..
        } = adopted.held;
        holder.commit_adoption().unwrap();
        let mut writer = File::from(master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"first\n").unwrap();
        assert!(read_until(&master, "still-running:first").contains("still-running:first"));
        drop(master);
        drop(child);
        // Simulate the next daemon's abrupt descriptor loss without Release.
        holder.detached = true;
        holder.control.shutdown(std::net::Shutdown::Both).unwrap();
        drop(holder);
        std::io::Write::write_all(&mut writer, b"rollback-replay\nrollback-replay\n").unwrap();
        drop(writer);
        drop(lease);
        let third = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("third"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("third"),
        };
        let lease = crate::daemon::HostLease::acquire(&paths, &third).unwrap();
        let (mut next, _) = inspect(&socket, &record, &third).unwrap();
        assert_eq!(next.previous_sources, vec![original.clone()]);
        let (current_only, _) = inspect_current(&socket, &record, &third).unwrap();
        assert_eq!(current_only.source, next.source);
        assert!(current_only.previous_sources.is_empty());
        assert!(current_only.relaunches.is_empty());
        next.previous_sources.push(next.source.clone());
        next.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: crate::model::HostSessionId::new("third"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("third"),
        };
        let mut without_immediate_source = next.clone();
        without_immediate_source.previous_sources.pop();
        let (exits, _) = crossbeam_channel::bounded(1);
        assert!(adopt_recoverable(&socket, exits, Some(without_immediate_source)).is_err());
        assert!(record.root.is_current());
        // The same successor can retry the identical allocation under its
        // existing lease, without fabricating a self-alias after a lost ACK.
        let retry_source = next.source.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        let replay = loop {
            let (exits, _) = crossbeam_channel::bounded(1);
            let Attachment::Parked(attempt) = attach(&socket, exits, Some(next.clone())).unwrap()
            else {
                panic!("the registered v5 holder must be parkable");
            };
            let output = attempt.0.output.clone();
            // Drop the parked custody as an abandoned successor would. No
            // acknowledgement or read of the PTY can consume its replay.
            drop(attempt);
            assert_eq!(next.source, retry_source);
            assert_eq!(
                crate::daemon::holder_registry::recovery_candidate(
                    &socket,
                    crate::daemon::holder_registry::Kind::Terminal,
                )
                .unwrap(),
                Some(record.clone()),
                "adoption rewrote the original holder role/identity"
            );
            if output.ends_with(b"\n")
                && String::from_utf8_lossy(&output)
                    .lines()
                    .filter(|line| *line == "still-running:rollback-replay")
                    .count()
                    == 2
            {
                break output;
            }
            assert!(
                Instant::now() < deadline,
                "orphan never buffered the fixture output"
            );
            thread::sleep(Duration::from_millis(10));
        };
        let (wire, _, _, archives_history) =
            inspect_replay(&socket, &record, &third, false).unwrap();
        assert!(archives_history);
        assert_eq!(wire.previous_sources, next.previous_sources[1..]);
        assert!(wire.archived_history.is_some());
        assert_eq!(
            wire.with_history().unwrap().previous_sources,
            next.previous_sources
        );
        let (exits, _) = crossbeam_channel::bounded(1);
        let Attachment::Parked(retry) = attach(&socket, exits, Some(next.clone())).unwrap() else {
            panic!("the next candidate must be able to park the same terminal");
        };
        assert_eq!(retry.0.output, replay);
        drop(retry);
        let transcript = directory.join("unopened-parked-transcript");
        let mut session = next.source.clone();
        session.transcript_path = Some(transcript.clone());
        let (worker, promotion) = crate::terminal::TerminalHandle::spawn_parked_for_update(
            session,
            crate::terminal::TerminalConfig {
                adoption: Some(socket.clone()),
                holder_recovery: Some(next.clone()),
                initially_visible: false,
                ..Default::default()
            },
            None,
            |_| {},
            |_| Ok(()),
        )
        .unwrap();
        assert!(worker.is_parked_for_update());
        assert_eq!(
            worker.input(b"finish\n".to_vec()),
            Err(crate::terminal::TerminalSendError::Closed)
        );
        assert!(matches!(
            worker.close_checked(true),
            crate::terminal_ipc::TerminalCloseResult::Unknown(_)
        ));
        assert!(
            !transcript.exists(),
            "the candidate did not open a transcript before activation"
        );
        drop(promotion);
        crate::test_timing::eventually("the abandoned parked worker to exit", || {
            worker.is_completed()
        });
        assert!(
            record.root.is_current(),
            "dropping the promotion ticket kept the original root"
        );
        let (exits, _) = crossbeam_channel::bounded(1);
        let mut protected =
            attach_with_replay_protection(&socket, exits, Some(next.clone()), true, false, 0)
                .unwrap()
                .into_worker();
        assert_eq!(protected.output, replay);
        protected.held.holder.commit_adoption().unwrap();
        let mut writer = File::from(protected.held.master.duplicate().unwrap());
        protected.held.holder.leave_for_successor();
        drop(protected);
        std::io::Write::write_all(&mut writer, b"fresh-after-ack\n").unwrap();
        drop(writer);
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut adopted, exited) = loop {
            let (exits, exited) = crossbeam_channel::bounded(1);
            let adopted =
                attach_with_replay_protection(&socket, exits, Some(next.clone()), false, false, 0)
                    .unwrap()
                    .into_worker();
            if String::from_utf8_lossy(&adopted.output)
                .lines()
                .any(|line| line == "still-running:fresh-after-ack")
            {
                break (adopted, exited);
            }
            drop(adopted);
            assert!(
                Instant::now() < deadline,
                "holder did not buffer the fresh tail"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert!(adopted.screen.ends_with(&replay));
        assert!(!String::from_utf8_lossy(&adopted.output).contains("rollback-replay"));
        assert!(!String::from_utf8_lossy(&adopted.screen).contains("fresh-after-ack"));
        assert!(adopted.screen_lost);
        assert_eq!(adopted.held.child.pid(), record.root.pid);
        adopted.held.holder.commit_adoption().unwrap();
        let mut writer = File::from(adopted.held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"finish\n").unwrap();
        // Darwin drains slave output before completing the root's exit.
        #[cfg(target_os = "macos")]
        assert!(read_until(&adopted.held.master, "completed-result").contains("completed-result"));
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            7
        );
        drop(writer);
        adopted.held.holder.detached = true;
        adopted
            .held
            .holder
            .control
            .shutdown(std::net::Shutdown::Both)
            .unwrap();
        drop(adopted);
        drop(lease);
        let final_proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("completed"),
            boot_id: boot.clone(),
            host_incarnation: crate::model::HostIncarnation::new("completed"),
        };
        let _lease = crate::daemon::HostLease::acquire(&paths, &final_proof).unwrap();
        let (mut completed, _) = inspect(&socket, &record, &final_proof).unwrap();
        completed.previous_sources.push(completed.source.clone());
        completed.source.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
            host_session_id: final_proof.host_session_id.clone(),
            boot_id: boot,
            host_incarnation: final_proof.host_incarnation.clone(),
        };
        let (exits, exited) = crossbeam_channel::bounded(1);
        let mut restored = adopt_recoverable(&socket, exits, Some(completed)).unwrap();
        assert_eq!(restored.held.child.pid(), record.root.pid);
        assert_eq!(
            exited
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .unwrap()
                .exit_code(),
            7
        );
        #[cfg(target_os = "linux")]
        assert!(String::from_utf8_lossy(&restored.output).contains("completed-result"));
        restored.held.holder.commit_adoption().unwrap();
        // This fixture has observed the exact root exit and drained retained
        // output, equivalent to the completed worker's close disposition.
        restored.held.holder.prove_cleanup();
        drop(restored);
        wait_gone(record.root.pid);
        wait_gone(record.holder.pid);
        assert!(
            registry::discover(&holders, &crate::daemon::read_boot_id().unwrap())
                .unwrap()
                .is_empty()
        );
        assert!(!socket.exists(), "explicit release removes its endpoint");
        assert!(registry::cleanup::confirmed(&original, &record, &final_proof).unwrap());
        let mut replacement = record.clone();
        replacement.holder.start += 1;
        assert!(
            !registry::cleanup::confirmed(&original, &replacement, &final_proof).unwrap(),
            "same terminal descriptor does not prove a different holder's cleanup"
        );
        let mut wrong = original.clone();
        wrong.launch.arguments.push("different".into());
        assert!(!registry::cleanup::confirmed(&wrong, &record, &final_proof).unwrap());
        drop(_lease);
        let retry = crate::model::HostSessionProof {
            host_incarnation: crate::model::HostIncarnation::new("close-retry"),
            ..final_proof
        };
        let _lease = crate::daemon::HostLease::acquire(&paths, &retry).unwrap();
        assert!(
            registry::cleanup::confirmed(&original, &record, &retry).unwrap(),
            "terminal proof survives the daemon loss between paired cleanup and native receipt confirmation"
        );

        let unusable_transcript = directory.join("unusable-transcript");
        std::fs::create_dir(&unusable_transcript).unwrap();
        let source = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            continuity: crate::model::TerminalContinuity::DetachedSameBoot {
                host_session_id: retry.host_session_id.clone(),
                boot_id: retry.boot_id.clone(),
                host_incarnation: retry.host_incarnation.clone(),
            },
            transcript_path: Some(unusable_transcript),
            ..original
        };
        let recovery = Recovery {
            source: source.clone(),
            previous_sources: Vec::new(),
            relaunches: Vec::new(),
            options: Default::default(),
            execution_environment: None,
            execution_recipe: None,
            archived_history: None,
        };
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut held = spawn_recoverable(
            command("echo ready; read line; [ \"$line\" = finish ]"),
            size(),
            exits,
            Some(recovery.clone()),
            false,
            None,
        )
        .unwrap();
        cleanup.holder = Some(PinnedProcess::open(holder_pid(&held)).unwrap());
        read_until(&held.master, "ready");
        let socket = registry::socket(&holders, source.id);
        held.holder.detach(&socket, b"", None).unwrap();
        drop(held);
        let (worker, mut promotion) = crate::terminal::TerminalHandle::spawn_parked_for_update(
            source,
            crate::terminal::TerminalConfig {
                adoption: Some(socket),
                holder_recovery: Some(recovery),
                initially_visible: false,
                ..Default::default()
            },
            None,
            |_| {},
            |_| Ok(()),
        )
        .unwrap();
        promotion.grant().unwrap();
        crate::test_timing::eventually("promotion despite an unusable transcript", || {
            promotion.outcome().unwrap().is_some()
        });
        assert!(!worker.startup_unresolved());
        assert!(worker.transcript_location().is_none());
        let events = worker.events();
        assert!(events.try_iter().any(|event| matches!(
            event,
            crate::terminal::TerminalEvent::Error {
                operation: "open transcript",
                ..
            }
        )));
        worker.input(b"finish\n".to_vec()).unwrap();
        crate::test_timing::eventually("the promoted terminal to accept input and exit", || {
            events.try_iter().any(|event| {
                matches!(
                    event,
                    crate::terminal::TerminalEvent::Completed { exit_code: 0, .. }
                )
            })
        });
    }

    #[test]
    fn killing_a_held_root_hangs_it_up() {
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(
            command("trap 'exit 3' HUP; echo ready; while :; do sleep 1; done"),
            size(),
            exits,
        )
        .unwrap();
        read_until(&held.master, "ready");
        held.child.kill().unwrap();
        let status = exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.exit_code(), 3);
        // A root that is already gone counts as hung up.
        held.child.kill().unwrap();
    }

    #[test]
    fn a_root_outliving_its_holder_reports_only_its_own_exit() {
        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = spawn(
            command("stty -echo; echo ready; read line; exit 4"),
            size(),
            exits,
        )
        .unwrap();
        read_until(&held.master, "ready");
        let holder = holder_pid(&held) as libc::pid_t;
        // SAFETY: signals a child this test spawned.
        assert_eq!(unsafe { libc::kill(holder, libc::SIGKILL) }, 0);
        // The root keeps its terminal, so its exit is not the holder's.
        assert!(exited.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(held.child.unreaped());

        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"\n").unwrap();
        assert!(matches!(
            exited.recv_timeout(Duration::from_secs(5)),
            Ok(Ok(None))
        ));
        drop(held);
    }

    /// Detaches a fresh terminal running `script` onto a socket in `directory`,
    /// once it printed "ready". Returns the socket and the root's pid.
    fn detached(script: &str, directory: &Path) -> (PathBuf, libc::pid_t) {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let Held {
            master,
            child,
            mut holder,
            ..
        } = spawn(command(script), size(), exits).unwrap();
        read_until(&master, "ready");
        let socket = directory.join("holder.sock");
        if let Err(error) = holder.detach(&socket, b"screen", None) {
            panic!("{error}");
        }
        // The daemon's descriptors close with it.
        (socket, child.pid())
    }

    #[test]
    fn a_detached_terminal_keeps_running_for_a_successor_with_its_output() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let gate = directory.path().join("detached-ready");
        let ready = directory.path().join("while-away-ready");
        let script = format!(
            "echo ready; while [ ! -f {} ]; do sleep 0.01; done; echo while-away; : > {}; read line; echo got:$line; exit 6",
            gate.display(),
            ready.display()
        );
        let (socket, root) = detached(&script, directory.path());
        // The initial PTY read cannot accidentally consume while-away output.
        std::fs::write(gate, b"").unwrap();
        // The marker follows the PTY write. The holder drains readable output
        // before answering adoption; elapsed wall time is not readiness.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "fixture did not emit detached output"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(alive(root));

        let (exits, exited) = crossbeam_channel::bounded(1);
        let Adopted {
            held,
            screen,
            output,
            screen_lost,
            ..
        } = adopt(&socket, exits).unwrap();
        assert!(!screen_lost);
        assert_eq!(held.child.pid(), root);
        assert!(held.child.unreaped());
        assert_eq!(screen, b"screen");
        assert!(
            String::from_utf8_lossy(&output).contains("while-away"),
            "{output:?}"
        );
        // The holder no longer listens once adopted. It removes its endpoint
        // after answering, so its successor may look first.
        let deadline = Instant::now() + Duration::from_secs(5);
        while socket.exists() {
            assert!(
                Instant::now() < deadline,
                "the adopted holder kept its endpoint"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"hello\n").unwrap();
        assert!(read_until(&held.master, "got:hello").contains("got:hello"));
        let status = exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.exit_code(), 6);
    }

    #[test]
    fn a_root_that_exits_while_detached_reports_to_its_successor() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, root) = detached("echo ready; sleep 0.2; exit 9", directory.path());
        wait_gone(root);

        let (exits, exited) = crossbeam_channel::bounded(1);
        let held = adopt(&socket, exits).unwrap().held;
        let status = exited
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.exit_code(), 9);
        // Reported once: the holder does not report it again.
        assert!(exited.recv_timeout(Duration::from_millis(200)).is_err());
        drop(held);
    }

    #[test]
    fn releasing_an_adopted_holder_hangs_up_its_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, root) = detached("echo ready; while :; do sleep 1; done", directory.path());
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let held = adopt(&socket, exits).unwrap().held;
        assert!(held.holder.pin.is_some());
        drop(held);
        wait_gone(root);
    }

    #[test]
    fn a_holder_can_be_detached_again_by_its_successor() {
        // Keep the socket namespace across build-slot resets if a step fails
        // before both pinned processes have exited.
        let directory = crate::test_fixture::try_tempdir_in(Path::new("/var/tmp"), "carry-")
            .unwrap()
            .keep();
        eprintln!("Terminal carry fixture: {}", directory.display());
        let (socket, root) = detached("stty -echo; echo ready; read line; exit 2", &directory);
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let mut held = adopt(&socket, exits).unwrap().held;
        held.holder
            .detach(&socket, b"again", None)
            .expect("detach again from the first successor");
        drop(held);
        let (exits, exited) = crossbeam_channel::bounded(1);
        let Adopted { held, screen, .. } = adopt(&socket, exits).unwrap();
        assert_eq!(held.child.pid(), root);
        // Each detach carries its own daemon's screen.
        assert_eq!(screen, b"again");
        let terminal_process = held.child.duplicate_pin().unwrap();
        let holder_process = held.holder.original_process_descriptor().unwrap().unwrap();
        let mut writer = File::from(held.master.duplicate().unwrap());
        std::io::Write::write_all(&mut writer, b"\n").unwrap();
        let status = exited
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(status.exit_code(), 2);
        drop(writer);
        drop(held);
        for (role, process) in [("terminal", terminal_process), ("holder", holder_process)] {
            assert!(
                process.wait_for_exit(Duration::from_secs(5)).unwrap(),
                "the original {role} outlived its terminal carry fixture"
            );
        }
        std::fs::remove_dir_all(&directory).expect("remove settled terminal carry fixture");
        assert!(!directory.try_exists().unwrap());
    }

    #[test]
    fn nothing_adopts_a_holder_that_is_not_listening() {
        let directory = tempfile::tempdir().unwrap();
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let error = match adopt(&directory.path().join("absent.sock"), exits) {
            Ok(_) => panic!("an absent holder must not be adopted"),
            Err(error) => error,
        };
        assert!(error.contains("absent.sock"), "{error}");
    }

    #[test]
    fn a_root_that_cannot_start_reports_why() {
        let (exits, _exited) = crossbeam_channel::bounded(1);
        let error = match spawn(
            CommandBuilder::new("/nonexistent/cagents-holder-test"),
            size(),
            exits,
        ) {
            Ok(_) => panic!("a missing program must not start"),
            Err(error) => error,
        };
        assert!(
            error.starts_with("spawn /nonexistent/cagents-holder-test:"),
            "{error}"
        );
    }
}
