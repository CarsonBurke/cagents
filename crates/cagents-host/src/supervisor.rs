//! A small process that starts the daemon again when it ends unasked, and that
//! puts another version of it in its place.
//!
//! The daemon starts its supervisor once it serves and hands it copies of its
//! listening socket and its lease. If the daemon then crashes or is killed,
//! both live on: clients that connect wait instead of being refused, nobody
//! else can take the daemon's place, and the supervisor starts the same program
//! again, which goes on with both. In between, the supervisor stands in for the
//! daemon in the lease, so that stopping the daemon then stops it instead. A
//! daemon that is meant to stop says so first (see
//! [`crate::daemon::supervision`]), and the supervisor lets go.
//!
//! An update is the same thing on purpose. The daemon names the program that
//! is to replace it, and goes on serving while the supervisor starts that one.
//! Once it is ready, the daemon lets go, ends, and the new one goes on with
//! the socket and the lease. Only an exit proves that nobody still writes to
//! the saved data, so no daemon is told to go before the one before it has
//! ended. For its first minute the new one is on trial: unless it serves in
//! time, says that all is well and lives, it is ended and the daemon from
//! before comes back. The supervisor's own image is that daemon's.
//!
//! The two watch each other. A daemon whose supervisor ended starts another,
//! and one on trial tells it what is to come back. While one lets go for
//! another version, that one has the place already and hears the one before it
//! if the supervisor ends, so that it goes on by itself.
//!
//! They talk over the socket that is the started one's standard input, in
//! frames of one JSON object each. A reader passes over fields it doesn't know,
//! as either can be older than the other.

use crate::{
    daemon::{
        self, HostLease, RuntimePaths, SUPERVISOR_NAME,
        supervision::{SERVICE, SUPERVISOR_ENV, TRIAL_ENV},
    },
    descriptor_frame::{FrameByteOrder, receive_json_with_fds_until, send_json_with_fds_until},
    instance::PassedFence,
    pinned_process::{PinnedProcess, peer_credentials},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsStr},
    fs::{self, File},
    io,
    ops::{Deref, DerefMut},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, ExitCode, ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

const SUPERVISE: &str = "--supervise";
/// Starts a daemon that goes on where one that ended left off.
pub const SUPERVISED: &str = "--supervised";
/// With [`SUPERVISED`]: another version still serves, and goes on if this one
/// had better not take its place.
pub const BESIDE_ANOTHER: &str = "--beside-another";

const DAEMON_NAME: &CStr = c"cagentsd";

const FRAME_LIMIT: usize = 64 * 1024;
const DESCRIPTOR_LIMIT: usize = 8;
/// For a frame whose first byte is there.
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// A process closes its descriptors a little before it is seen to have ended.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a daemon that is leaving waits for its supervisor to have ended.
const LETTING_GO: Duration = Duration::from_secs(2);
/// How long another version may take to be ready while this one still serves.
const WARMING: Duration = Duration::from_secs(10);
/// How much of that it waits to hear whether it was taken back.
const ASKING: Duration = Duration::from_secs(2);
/// How long another version waits, while the one before it still serves, until
/// its program is read from the disk.
const READING: Duration = Duration::from_secs(3);
/// It says that it is ready no later than this after it began, whatever is
/// still to be read. [`WARMING`] is over soon after.
const READ_BY: Duration = Duration::from_secs(5);
/// How often it looks what is still missing.
const LOOK: Duration = Duration::from_millis(50);
/// How long a daemon may take to let go before it is killed.
const PARTING: Duration = Duration::from_secs(5);
/// How long a new supervisor may take to accept the listener, or another
/// version from its predecessor's end to serving.
const STARTING: Duration = Duration::from_secs(10);
/// How long another version is on trial from when it serves.
const TRIAL: Duration = Duration::from_secs(60);
/// A process that ends this soon after its start may do so every time.
const SOON: Duration = Duration::from_secs(60);
/// Before each start, by how many daemons in a row ended soon.
const PAUSES: [Duration; 6] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
];
/// A longer pause ends after this as soon as a client waits for the daemon.
const UNDISTURBED: Duration = Duration::from_secs(5);
/// From this many daemons in a row that ended soon, the person is told.
const TOLD_FROM: u32 = 3;
/// After this many daemons in a row that ended before their start was
/// finished, the supervisor lets go. Whoever starts the next one is told why
/// it fails.
const UNSERVED_LIMIT: u32 = 3;
/// After this many supervisors in a row that ended soon, a daemon goes on
/// without one. The pauses between them are shorter than [`LETTING_GO`].
const SUPERVISOR_LIMIT: u32 = 3;
/// How often a daemon without one looks how its trial goes.
const PROVING: Duration = Duration::from_millis(250);

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Word {
    // What a daemon says.
    /// It can go on with the place of the one before it. It has taken nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    ready: bool,
    /// With `ready`: it understands `stand_by`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    stands_by: bool,
    /// It can't go on, or not let go now, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    cant: Option<String>,
    /// It serves. The first one brings what the next daemon needs, as does a
    /// later one when that has changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    serving: Option<Serving>,
    /// With `serving` when the daemon is about to exit. Its new supervisor
    /// echoes this once it has the listener and lease.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    restart: bool,
    /// Its start is finished. It serves before that, but one that ends without
    /// having said this couldn't start.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    started: bool,
    /// Its version is what starts from now on, or another was chosen instead.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    selected: bool,
    /// While on trial: everything the one before it had in hand goes on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    healthy: bool,
    /// While on trial and healthy: finish the trial now so this version can be
    /// selected before moving on to another one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    keep_now: bool,
    /// While on trial: something doesn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    unwell: Option<Unwell>,
    /// Another program is to take its place.
    #[serde(skip_serializing_if = "Option::is_none")]
    replace: Option<Replace>,
    /// It has let go and ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    gone: Option<Note>,
    /// It stops because it should: [`daemon::supervision::LEAVING`]. The
    /// supervisor says it to a daemon that stands by, which is to stop too.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    leaving: bool,

    // What the supervisor says.
    /// The daemon before this one is about to let go. If the supervisor ends
    /// before it says `go`, this one takes the place by itself. The place comes
    /// along as descriptors.
    #[serde(skip_serializing_if = "Option::is_none")]
    stand_by: Option<StandBy>,
    /// The daemon before this one has ended. Its place is this one's.
    #[serde(skip_serializing_if = "Option::is_none")]
    go: Option<Go>,
    /// Let go of everything and end: another one is ready.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    let_go: bool,
    /// The other program doesn't take its place, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
    /// The same, though nothing was found wrong with it: this daemon couldn't
    /// let go. It can be asked for again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    put_off: bool,
    /// The trial is over, and this version stays. The supervisor ends, so that
    /// this daemon starts one of its own version.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    kept: bool,

    /// What each descriptor that came along is, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    descriptors: Vec<String>,
    /// The launch fence, with `gone` and with `go`: it goes from one daemon to
    /// the next without being free. It comes along as descriptors.
    #[serde(skip)]
    fence: Option<PassedFence>,
    /// With `stand_by`: the supervisor's end of its channel to the daemon
    /// before. That one goes on speaking to whoever has it.
    #[serde(skip)]
    before: Option<OwnedFd>,
}

/// What a daemon needs to take the place of the one before it without the
/// supervisor.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct StandBy {
    go: Go,
    /// The process of the one before, unless that had ended already.
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Serving {
    /// The daemon's own arguments, for the next one.
    arguments: Vec<String>,
    /// The daemon is on trial. The supervisor that began the trial knows; one
    /// that takes over from it goes on with the trial.
    #[serde(skip_serializing_if = "Option::is_none")]
    trial: Option<Before>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instead: Option<Instead>,
    /// Its version stays, but another one is still what starts.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unselected: bool,
}

/// The daemon's version didn't do in its trial, but goes on: the one from
/// before can't. A version with a fault is better than none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Instead {
    /// What was wrong with it, as in [`Unfit`].
    reason: String,
    /// The one from before never can again. So this one is to be selected once
    /// it has lived as long as a trial takes. Otherwise the next ordinary
    /// start tries the one from before again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    for_good: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Replace {
    program: PathBuf,
    /// It was tried already and came to nothing, though it wasn't at fault.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    again: bool,
}

/// The daemon that comes back if another version doesn't do in its place.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Before {
    program: PathBuf,
    arguments: Vec<String>,
    /// As in [`Replace`], of the version on trial.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    again: bool,
    /// As in [`Serving`], for when it comes back.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unselected: bool,
}

/// What only the daemon that let go knew. After a crash there is none, so
/// every field may be missing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Note {
    /// The chats and terminals it had in hand.
    pub sessions: Vec<uuid::Uuid>,
    /// The processes of the windows that were connected to it.
    pub windows: Vec<u32>,
    /// Its own start had failed for good
    /// ([`Retained`](crate::terminal_ipc::StartupState::Retained)).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unrestored: bool,
    /// What is saved here that it couldn't open, such as "projects".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub without: Vec<String>,
}

impl Note {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What doesn't go on in a version on trial.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Unwell {
    /// One clause for a person, such as "a window didn't connect again".
    pub why: String,
    /// What it waited for in vain, if that is why.
    #[serde(skip_serializing_if = "Note::is_empty")]
    pub missing: Note,
}

impl From<String> for Unwell {
    fn from(why: String) -> Self {
        Self {
            why,
            missing: Note::default(),
        }
    }
}

impl From<&str> for Unwell {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Go {
    /// How many daemons in a row have ended soon after their start.
    deaths: u32,
    /// How the last one ended, where the supervisor could see it.
    ended: Option<String>,
    /// The daemon before this one let go for it.
    replaces: Option<Note>,
    /// This one is on trial, and says whether it is healthy.
    trial: Option<Before>,
    /// This one comes back because another version didn't do. Every daemon
    /// hears so until one has lived for a while: the first may have ended
    /// before anybody asked it.
    back: Option<Back>,
    instead: Option<Instead>,
    /// The one before it ended before its version was selected, as in
    /// [`Serving`]. That is left to this one.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unselected: bool,
}

/// How another version came to nothing in a daemon's place.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Back {
    unfit: Unfit,
    /// What it waited for in vain.
    missing: Note,
    /// As in [`Replace`].
    again: bool,
}

impl Back {
    /// Whether the version may not have been at fault: what it waited for in
    /// vain may not go on in the one from before either.
    fn in_doubt(&self) -> bool {
        !self.missing.is_empty() && !self.again
    }
}

/// Another program that was to take a daemon's place, and doesn't.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Unfit {
    pub program: PathBuf,
    /// One clause for a person, such as "it ended unexpectedly".
    pub reason: String,
}

/// What one daemon leaves the next.
struct Kept {
    listener: UnixListener,
    lock: File,
}

impl Kept {
    const LISTENER: &str = "listener";
    const LOCK: &str = "lock";
    const FENCE: &str = "fence";
    const DECLARATION: &str = "declaration";
    const BEFORE: &str = "before";

    /// Gives `word` what came along with it, and returns the place if that did.
    fn from_descriptors(word: &mut Word, descriptors: Vec<OwnedFd>) -> io::Result<Option<Self>> {
        let names = std::mem::take(&mut word.descriptors);
        if names.len() != descriptors.len() {
            return Err(invalid("descriptors came without their names"));
        }
        let (mut listener, mut lock) = (None, None);
        let (mut fence, mut declaration) = (None, None);
        for (name, descriptor) in names.iter().zip(descriptors) {
            match name.as_str() {
                Self::LISTENER => listener = Some(UnixListener::from(descriptor)),
                Self::LOCK => lock = Some(File::from(descriptor)),
                Self::FENCE => fence = Some(descriptor),
                Self::DECLARATION => declaration = Some(descriptor),
                Self::BEFORE => word.before = Some(descriptor),
                _ => {}
            }
        }
        let kept = match (listener, lock) {
            (Some(listener), Some(lock)) => Some(Self { listener, lock }),
            (None, None) => None,
            _ => return Err(invalid("the listener and the lease come together")),
        };
        word.fence = fence.map(|fence| PassedFence { fence, declaration });
        Ok(kept)
    }

    /// Has the lease name this process until the next daemon has it.
    fn stand_in(&self) {
        // The last daemon may have ended while it wrote its record. Then this
        // process can only be stopped by its own number.
        if let Err(error) = daemon::stand_in_for_daemon(&self.lock) {
            eprintln!("cagentsd supervisor: stand in for the daemon: {error}");
        }
    }

    /// Returns once a client waits to be let in, or after `patience`.
    fn await_client(&self, patience: Duration) -> io::Result<()> {
        let mut arriving = [libc::pollfd {
            fd: self.listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let patience = libc::c_int::try_from(patience.as_millis()).unwrap_or(libc::c_int::MAX);
        match crate::descriptor::poll_with_slack(&mut arriving, patience, Duration::ZERO) {
            Err(error) if error.kind() != io::ErrorKind::Interrupted => Err(error),
            _ => Ok(()),
        }
    }

    /// Whether the lease is still the one that `path` names. A runtime
    /// directory that was removed has no daemon to come back.
    fn is_current(&self, path: &Path) -> io::Result<bool> {
        let kept = self.lock.metadata()?;
        match fs::symlink_metadata(path) {
            Ok(named) => Ok((named.dev(), named.ino()) == (kept.dev(), kept.ino())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// What happens to a process when the one that started it ends.
#[derive(Clone, Copy)]
enum Ends {
    /// It is told to stop.
    WithThis,
    ByItself,
}

/// Whether this thread's process is told to stop when its parent ends. Only
/// Linux tells it; elsewhere [`Channel::ended`] is asked in time.
fn end_with_parent(told: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    // SAFETY: prctl takes scalar arguments and is async-signal-safe.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, if told { libc::SIGTERM } else { 0 }) } == -1 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    let _ = told;
    Ok(())
}

struct Channel(UnixStream);

impl Channel {
    /// Confirms that an inherited descriptor is a connected Unix stream
    /// channel, even if the peer already exited after writing its initial
    /// frame and kept descriptors into the socket buffer.
    fn verify_connected(channel: &UnixStream) -> io::Result<()> {
        match channel.peer_addr() {
            Ok(_) => Ok(()),
            // Darwin returns EINVAL from getpeername once the peer closes its
            // end of a socketpair (SS_CANTRCVMORE | SS_CANTSENDMORE), and
            // ENOTCONN if disconnected before this process starts. LOCAL_PEERCRED
            // stays readable only on a Unix stream socket that was connected.
            #[cfg(target_os = "macos")]
            Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOTCONN)) => {
                channel.local_addr()?;
                crate::pinned_process::peer_uid(channel)?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Takes the channel this process was started with, and leaves nothing on
    /// standard input.
    fn from_stdin() -> io::Result<Self> {
        let channel = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        Self::verify_connected(&channel)?;
        let null = File::open("/dev/null")?;
        // SAFETY: standard input is this process's own, and the copy above is
        // the one that is used.
        if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(channel))
    }

    /// Starts `program`, or a copy of this process, on a new channel.
    fn start(
        program: Option<&Path>,
        name: &OsStr,
        arguments: &[String],
        ends: Ends,
    ) -> io::Result<(Self, Child)> {
        let (ours, theirs) = UnixStream::pair()?;
        let mut command = crate::descriptor_limit::companion(match program {
            Some(program) => program.to_owned(),
            None => own_program()?,
        });
        command
            .arg0(name)
            .args(arguments)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .process_group(0);
        // What an update gave the first daemon was for that one only.
        crate::install_guard::sanitize_child_environment(&mut command);
        // SAFETY: the hook only marks descriptors close-on-exec and sets which
        // signal follows the parent's end.
        unsafe {
            command.pre_exec(move || {
                if matches!(ends, Ends::WithThis) {
                    end_with_parent(true)?;
                }
                daemon::seal_inherited_descriptors()
            })
        };
        let child = command.spawn()?;
        // The command's copy of the other end goes with it.
        drop(command);
        Ok((Self(ours), child))
    }

    /// Starts a supervisor of this process's version.
    fn supervisor() -> io::Result<(Self, Child)> {
        Self::start(
            None,
            OsStr::from_bytes(SUPERVISOR_NAME.to_bytes()),
            &[SUPERVISE.to_owned()],
            Ends::ByItself,
        )
    }

    fn say(&self, word: &Word) -> io::Result<()> {
        self.frame(word, &[])
    }

    fn hand_over(&self, word: Word, kept: &Kept) -> io::Result<()> {
        self.pass_on(word, Some(kept))
    }

    /// Only the daemon that starts its own supervisor just before exiting
    /// needs a receipt. On Darwin an unread message alone cannot keep a
    /// Unix listener alive. Both ends here run the same program.
    fn restart(&self, serving: Serving, kept: &Kept) -> io::Result<()> {
        self.hand_over(
            Word {
                serving: Some(serving),
                restart: true,
                ..Word::default()
            },
            kept,
        )?;
        let (reply, _) = self.receive_until(Instant::now() + STARTING)?;
        if !reply.restart {
            return Err(invalid("the new supervisor didn't confirm the listener"));
        }
        Ok(())
    }

    /// Says `word`, and sends along what belongs to it. This process has the
    /// launch fence no longer than that: a version that doesn't know it by its
    /// name takes it anew.
    fn pass_on(&self, mut word: Word, kept: Option<&Kept>) -> io::Result<()> {
        let (fence, before) = (word.fence.take(), word.before.take());
        let mut along = Vec::new();
        if let Some(kept) = kept {
            along.push((Kept::LISTENER, kept.listener.as_fd()));
            along.push((Kept::LOCK, kept.lock.as_fd()));
        }
        if let Some(passed) = &fence {
            along.push((Kept::FENCE, passed.fence.as_fd()));
            if let Some(declaration) = &passed.declaration {
                along.push((Kept::DECLARATION, declaration.as_fd()));
            }
        }
        if let Some(before) = &before {
            along.push((Kept::BEFORE, before.as_fd()));
        }
        let (names, descriptors): (Vec<_>, Vec<_>) = along
            .into_iter()
            .map(|(name, descriptor)| (name.to_owned(), descriptor))
            .unzip();
        word.descriptors = names;
        self.frame(&word, &descriptors)
    }

    fn frame(&self, word: &Word, descriptors: &[BorrowedFd<'_>]) -> io::Result<()> {
        send_json_with_fds_until(
            &self.0,
            word,
            descriptors,
            Instant::now() + FRAME_TIMEOUT,
            FRAME_LIMIT,
            DESCRIPTOR_LIMIT,
            FrameByteOrder::LittleEndian,
        )
        .map_err(io::Error::other)
    }

    /// What poll sees of the other end now.
    fn activity(&self) -> io::Result<libc::c_short> {
        let mut other = [libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        loop {
            match crate::descriptor::poll_with_slack(&mut other, 0, Duration::ZERO) {
                Ok(_) => return Ok(other[0].revents),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Whether the other end has ended. What it said before may still wait.
    fn ended(&self) -> io::Result<bool> {
        Ok(self.activity()? & libc::POLLHUP != 0)
    }

    /// Whether the supervisor at the other end was told to stop while this
    /// daemon stood by. What else it may have said by now can wait no more.
    fn says_to_leave(&self) -> io::Result<bool> {
        // At the end of what it said, it can't be understood.
        Ok(self.activity()? != 0 && self.receive().is_ok_and(|(word, _)| word.leaving))
    }

    /// Waits for the next word as long as it takes.
    ///
    /// # Errors
    ///
    /// The other end was closed, or can't be understood.
    fn receive(&self) -> io::Result<(Word, Option<Kept>)> {
        crate::descriptor::wait_for_activity(self.0.as_fd(), libc::POLLIN, None)?;
        self.receive_until(Instant::now() + FRAME_TIMEOUT)
    }

    fn receive_until(&self, deadline: Instant) -> io::Result<(Word, Option<Kept>)> {
        let (mut word, descriptors) = receive_json_with_fds_until::<Word>(
            &self.0,
            deadline,
            FRAME_LIMIT,
            DESCRIPTOR_LIMIT,
            FrameByteOrder::LittleEndian,
        )
        .map_err(io::Error::other)?;
        let kept = Kept::from_descriptors(&mut word, descriptors)?;
        Ok((word, kept))
    }
}

/// What starts this very program again.
///
/// Linux starts the running image, whatever became of its file. Darwin only
/// starts files. The clone that [`crate::process::own_image`] makes there
/// wouldn't do: a daemon finds its installation by where its program is. An
/// installed version's files never change.
fn own_program() -> io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        Ok("/proc/self/exe".into())
    } else {
        crate::process::current_executable()
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Runs the supervisor if this process was started as one. Call from the
/// single-threaded entry point.
pub fn run_if_requested() -> Option<ExitCode> {
    if std::env::args_os().nth(1)? != SUPERVISE {
        return None;
    }
    Some(match supervise() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cagentsd supervisor: {error}");
            ExitCode::FAILURE
        }
    })
}

fn supervise() -> io::Result<()> {
    crate::process::set_name(SUPERVISOR_NAME);
    daemon::seal_inherited_descriptors()?;
    let channel = Channel::from_stdin()?;
    let lock = RuntimePaths::discover().map_err(io::Error::other)?.lock;
    let (mut service, serving, kept) = Service::parent(channel)?;
    let mut place = Place {
        kept,
        program: None,
        arguments: serving.arguments,
        back: None,
        instead: serving.instead,
        unselected: serving.unselected,
    };
    let mut deaths = Deaths::default();
    let mut outcome = match serving.trial {
        Some(before) => {
            // This process is of the version on trial.
            place.program = Some(before.program.clone());
            let program = crate::process::current_executable()?;
            service.stand_trial(program, before, &mut place)?
        }
        None => service.follow(&mut place)?,
    };
    loop {
        if let Outcome::Returned(returned) = outcome {
            service = *returned;
            outcome = service.follow(&mut place)?;
            continue;
        }
        place.unselected &= !service.has_selected;
        let (mut lived, mut served, ended) = match outcome {
            Outcome::Settled => return Ok(()),
            Outcome::Died(Some(status)) if needs_newer(status) => {
                // Starting it again wouldn't help. If there is no newer one,
                // whoever starts the next is told so.
                if !place.goes_to_the_unfit(true) {
                    return Err(io::Error::other(NEEDS_NEWER));
                }
                (SOON, true, Some(status))
            }
            Outcome::Died(status) => {
                let lived = service.started.elapsed();
                let served = service.has_started;
                if served && service.served.is_some_and(|since| since.elapsed() >= SOON) {
                    place.back = None;
                }
                (lived, served, status)
            }
            // The other version's end says nothing about this one.
            Outcome::Back => (SOON, true, None),
            Outcome::Returned(_) => unreachable!("handled above"),
        };
        service = loop {
            let Some(pause) = deaths.after(lived, served) else {
                // What keeps it from starting may pass, such as a full disk.
                if place.goes_to_the_unfit(false) {
                    (lived, served) = (SOON, true);
                    continue;
                }
                return Err(io::Error::other(format!(
                    "{UNSERVED_LIMIT} daemons in a row ended before they had started"
                )));
            };
            place.kept.stand_in();
            let undisturbed = pause.min(UNDISTURBED);
            thread::sleep(undisturbed);
            place.kept.await_client(pause - undisturbed)?;
            if !place.kept.is_current(&lock)? {
                return Ok(());
            }
            match Service::start(place.program.as_deref(), &place.arguments) {
                Ok(mut service) => {
                    let go = Go {
                        deaths: deaths.soon,
                        ended: ended.map(|status| status.to_string()),
                        back: place.back.clone(),
                        instead: place.instead.clone(),
                        unselected: place.unselected,
                        ..Go::default()
                    };
                    service.go(go, None, &place.kept);
                    break service;
                }
                Err(error) => eprintln!("cagentsd supervisor: start the daemon again: {error}"),
            }
            (lived, served) = (Duration::ZERO, false);
        };
        outcome = service.follow(&mut place)?;
    }
}

/// What a daemon has while it serves, for the one after it.
struct Place {
    kept: Kept,
    /// `None` for the supervisor's own.
    program: Option<PathBuf>,
    arguments: Vec<String>,
    /// The version that didn't do, until the one from before has served for a
    /// while.
    back: Option<Back>,
    instead: Option<Instead>,
    /// As in [`Serving`].
    unselected: bool,
}

impl Place {
    /// What comes back if another version doesn't do here.
    fn before(&self, again: bool) -> io::Result<Before> {
        Ok(Before {
            program: match &self.program {
                Some(program) => program.clone(),
                None => crate::process::current_executable()?,
            },
            arguments: self.arguments.clone(),
            again,
            unselected: self.unselected,
        })
    }

    /// Takes what a daemon said about it, and returns whether it serves. One
    /// that had to listen anew says so before it serves.
    fn hears(&mut self, serving: Option<Serving>, changed: Option<Kept>) -> bool {
        if let Some(changed) = changed {
            self.kept = changed;
        }
        let Some(serving) = serving else {
            return false;
        };
        self.arguments = serving.arguments;
        self.unselected = serving.unselected;
        true
    }

    /// Goes on with the version that didn't do, now that the one from before
    /// can't go on either. `for_good` says that it never can again, such as with
    /// what was saved meanwhile. Returns whether there is one.
    fn goes_to_the_unfit(&mut self, for_good: bool) -> bool {
        let Some(Back {
            unfit: Unfit { program, reason },
            ..
        }) = self.back.take()
        else {
            return false;
        };
        eprintln!(
            "cagentsd supervisor: the version from before can't go on, so {} does",
            program.display()
        );
        self.program = Some(program);
        self.instead = Some(Instead { reason, for_good });
        self.unselected = false;
        true
    }

    /// Whether the version in it is to be selected without a trial.
    fn chosen(&self) -> bool {
        self.instead
            .as_ref()
            .is_some_and(|instead| instead.for_good)
    }
}

/// What the supervisor does after a daemon.
enum Outcome {
    /// It stops, runs on under another supervisor, or was replaced for good.
    Settled,
    /// It ended unasked, so it is started again.
    Died(Option<ExitStatus>),
    /// It let go for another version, which didn't do: [`Place::back`].
    Back,
    /// The version on trial gave its place back to the one before it.
    Returned(Box<Service>),
}

/// What the daemons that ended say about starting another.
#[derive(Default)]
struct Deaths {
    /// In a row, each soon after its start.
    soon: u32,
    /// In a row, each before its start was finished.
    unserved: u32,
}

impl Deaths {
    /// How long to wait before the next start, or `None` to give up.
    fn after(&mut self, lived: Duration, served: bool) -> Option<Duration> {
        self.soon = if lived < SOON { self.soon + 1 } else { 1 };
        self.unserved = if served { 0 } else { self.unserved + 1 };
        (self.unserved < UNSERVED_LIMIT)
            .then(|| PAUSES[(self.soon as usize - 1).min(PAUSES.len() - 1)])
    }
}

/// A daemon as its supervisor sees it.
struct Service {
    /// `None` once it can't be heard any more.
    channel: Option<Channel>,
    /// `None` for one that had ended before it could be watched.
    process: Option<PinnedProcess>,
    /// The first daemon started the supervisor; the supervisor starts the rest.
    child: Option<Child>,
    /// When a process that can't be heard counts as running on.
    silent_from: Option<Instant>,
    started: Instant,
    /// Since when it has served.
    served: Option<Instant>,
    /// Its start is finished.
    has_started: bool,
    /// Its version was still to be selected, and that is done.
    has_selected: bool,
    /// It takes the place by itself if this supervisor ends: [`StandBy`].
    stands_by: bool,
}

/// What reaches the supervisor from a daemon.
enum Heard {
    Said(Box<Word>, Option<Kept>),
    Ended(Option<ExitStatus>),
    /// It runs on without being heard.
    Silent,
}

/// Waits for the first of `services` to say something or end, until `deadline`.
fn hear(
    services: &mut [&mut Service],
    deadline: Option<Instant>,
) -> io::Result<Option<(usize, Heard)>> {
    loop {
        let watched = |descriptor| libc::pollfd {
            fd: descriptor,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut activity = Vec::with_capacity(2 * services.len());
        for (index, service) in services.iter().enumerate() {
            if service.channel.is_none() && service.process.is_none() {
                return Ok(Some((index, Heard::Ended(None))));
            }
            // Poll passes over a negative descriptor.
            activity.push(watched(
                service.channel.as_ref().map_or(-1, |own| own.0.as_raw_fd()),
            ));
            activity.push(watched(
                service
                    .process
                    .as_ref()
                    .map_or(-1, |own| own.exit_readiness().as_raw_fd()),
            ));
        }
        let wake = services
            .iter()
            .filter_map(|service| service.silent_from)
            .chain(deadline)
            .min();
        let timeout = wake.map_or(-1, |wake| {
            let left = wake.saturating_duration_since(Instant::now());
            // Rounded up, so that the moment has passed when poll returns.
            left.as_millis() as libc::c_int + 1
        });
        match crate::descriptor::poll_with_slack(&mut activity, timeout, Duration::ZERO) {
            Ok(0) => {
                let now = Instant::now();
                if let Some(index) = services
                    .iter()
                    .position(|service| service.silent_from.is_some_and(|from| from <= now))
                {
                    return Ok(Some((index, Heard::Silent)));
                }
                if deadline.is_some_and(|deadline| deadline <= now) {
                    return Ok(None);
                }
                continue;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        for (index, service) in services.iter_mut().enumerate() {
            // What it said comes before that it ended.
            if activity[2 * index].revents != 0
                && let Some(channel) = &service.channel
            {
                match channel.receive() {
                    Ok((word, kept)) => {
                        service.has_started |= word.started;
                        service.has_selected |= word.selected;
                        return Ok(Some((index, Heard::Said(Box::new(word), kept))));
                    }
                    Err(_) => {
                        service.channel = None;
                        service.silent_from = Some(Instant::now() + EXIT_TIMEOUT);
                    }
                }
            } else if activity[2 * index + 1].revents != 0 {
                return Ok(Some((index, Heard::Ended(service.status()))));
            }
        }
    }
}

impl Service {
    /// The daemon that lets go, as the one that stands by hears it.
    fn letting_go(channel: Option<OwnedFd>, process: Option<u32>) -> io::Result<Self> {
        let channel = channel.ok_or_else(|| invalid("the daemon before can't be heard"))?;
        let process = match process.map(PinnedProcess::open_unreaped).transpose() {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                None
            }
            process => process?,
        };
        Ok(Self {
            channel: Some(Channel(channel.into())),
            process,
            child: None,
            silent_from: None,
            started: Instant::now(),
            served: Some(Instant::now()),
            has_started: true,
            has_selected: false,
            stands_by: false,
        })
    }

    /// Takes the listener and lease from the daemon that started this
    /// supervisor before telling it that it can exit.
    fn parent(channel: Channel) -> io::Result<(Self, Serving, Kept)> {
        let (word, kept) = channel.receive()?;
        let (Some(serving), Some(kept)) = (word.serving, kept) else {
            return Err(invalid("the daemon didn't say what it serves with"));
        };
        let process = match peer_credentials(&channel.0) {
            Ok(peer) => match PinnedProcess::socket_peer(&channel.0, peer.pid) {
                Ok(process) => Some(process),
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        // Which one says that it was reaped depends on the kernel.
                        || matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EINVAL)) =>
                {
                    None
                }
                Err(error) => return Err(error),
            },
            // Darwin stops answering LOCAL_PEERPID once the peer has closed its
            // end of the socketpair, even while its initial frame still waits.
            #[cfg(target_os = "macos")]
            Err(error) if error.raw_os_error() == Some(libc::ENOTCONN) => None,
            Err(error) => return Err(error),
        };
        if word.restart {
            channel.say(&Word {
                restart: true,
                ..Word::default()
            })?;
        }
        let service = Self {
            channel: Some(channel),
            process,
            child: None,
            silent_from: None,
            started: Instant::now(),
            served: Some(Instant::now()),
            has_started: false,
            has_selected: false,
            stands_by: false,
        };
        Ok((service, serving, kept))
    }

    /// Starts `program`, or the supervisor's own, which waits to be told to go.
    fn start(program: Option<&Path>, arguments: &[String]) -> io::Result<Self> {
        let started = Instant::now();
        let name = match program {
            Some(program) => program.to_owned(),
            None => crate::process::current_executable()?,
        };
        let arguments = [&[SUPERVISED.to_owned()], arguments].concat();
        // Until the lease names it, whoever stops the daemon stops this process.
        let (channel, child) =
            Channel::start(program, name.as_os_str(), &arguments, Ends::WithThis)?;
        // It is this process's own child, so the number stays its own.
        let process = PinnedProcess::open_unreaped(child.id())?;
        Ok(Self {
            channel: Some(channel),
            process: Some(process),
            child: Some(child),
            silent_from: None,
            started,
            served: None,
            has_started: false,
            has_selected: false,
            stands_by: false,
        })
    }

    /// Hands it the place of the one before it, and the launch fence if that
    /// one passed it on.
    fn go(&mut self, go: Go, fence: Option<PassedFence>, kept: &Kept) {
        let word = Word {
            go: Some(go),
            fence,
            ..Word::default()
        };
        // One that already ended is seen to have by its process, and one that
        // was told nothing ends when the channel closes.
        if let Some(channel) = &self.channel
            && channel.hand_over(word, kept).is_err()
        {
            self.channel = None;
            self.silent_from = Some(Instant::now() + EXIT_TIMEOUT);
        }
    }

    /// Says something that nothing depends on: whoever can't hear it any more
    /// is seen to end.
    fn tell(&self, word: &Word) {
        if let Some(channel) = &self.channel {
            let _ = channel.say(word);
        }
    }

    /// Waits until this one has ended or `other` has something to say, and
    /// returns whether it ended.
    fn ends_before_word_from(&self, other: &Channel) -> bool {
        let Some(process) = &self.process else {
            return false;
        };
        let mut activity =
            [process.exit_readiness().as_raw_fd(), other.0.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        loop {
            match crate::descriptor::poll_with_slack(&mut activity, -1, Duration::ZERO) {
                Ok(_) => return activity[0].revents != 0,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }

    fn status(&mut self) -> Option<ExitStatus> {
        self.child.as_mut().and_then(|child| child.wait().ok())
    }

    /// Kills it, and returns once it has ended: only then is whatever it had in
    /// its hands free.
    fn kill(&mut self) -> io::Result<()> {
        if let Some(process) = &self.process {
            process.signal(libc::SIGKILL)?;
            crate::descriptor::wait_for_activity(process.exit_readiness(), libc::POLLIN, None)?;
        }
        self.status();
        // What it said last and nobody heard may hold the launch fence.
        self.channel = None;
        Ok(())
    }

    /// Follows the daemon until it ends or needs this supervisor no more.
    fn follow(&mut self, place: &mut Place) -> io::Result<Outcome> {
        loop {
            let chosen = self
                .served
                .filter(|_| self.has_started && place.chosen())
                .map(|since| since + trial());
            match hear(&mut [&mut *self], chosen)? {
                Some((_, Heard::Said(word, _))) if word.leaving => return Ok(Outcome::Settled),
                Some((_, Heard::Said(word, changed))) => {
                    if place.hears(word.serving, changed) {
                        self.served.get_or_insert_with(Instant::now);
                    }
                    if let Some(replace) = word.replace
                        && let Some(outcome) = self.replace(replace, place)?
                    {
                        return Ok(outcome);
                    }
                }
                Some((_, Heard::Ended(status))) => return Ok(Outcome::Died(status)),
                Some((_, Heard::Silent)) => return Ok(Outcome::Settled),
                None => {
                    self.keep();
                    return Ok(Outcome::Settled);
                }
            }
        }
    }

    /// Puts a daemon of another program in this one's place. `None` if this
    /// one goes on.
    fn replace(&mut self, replace: Replace, place: &mut Place) -> io::Result<Option<Outcome>> {
        let Replace { program, again } = replace;
        place.back = None;
        let refuse = |old: &Self, why: String| {
            eprintln!(
                "cagentsd supervisor: {} isn't used: {why}",
                program.display()
            );
            old.tell(&Word {
                refused: Some(why),
                ..Word::default()
            });
        };
        place.unselected &= !self.has_selected;
        let started = place.before(again).and_then(|before| {
            let arguments = [&[BESIDE_ANOTHER.to_owned()], &place.arguments[..]].concat();
            Ok((before, Self::start(Some(&program), &arguments)?))
        });
        let (before, mut new) = match started {
            Ok(started) => started,
            Err(error) => {
                refuse(self, format!("it can't be started ({error})"));
                return Ok(None);
            }
        };
        match self.await_ready(&mut new, place, None)? {
            Warmed::Ready => {}
            Warmed::Refused(why) => {
                new.kill()?;
                refuse(self, why);
                return Ok(None);
            }
            Warmed::Without(outcome) => {
                new.kill()?;
                return Ok(Some(outcome));
            }
            Warmed::Silent => {
                new.kill()?;
                return Ok(Some(Outcome::Settled));
            }
        }
        let mut go = Go {
            trial: Some(before.clone()),
            ..Go::default()
        };
        let (replaces, fence) = match self.part(&new, &go, &place.kept, None)? {
            Parted::Gone(note, fence) => (note, fence),
            Parted::Hangs(note, fence) => {
                eprintln!("cagentsd supervisor: the daemon doesn't let go, so it is ended");
                self.kill()?;
                (note, fence)
            }
            Parted::Stays(why) => {
                new.kill()?;
                eprintln!(
                    "cagentsd supervisor: {} has to wait: {why}",
                    program.display()
                );
                self.tell(&Word {
                    put_off: true,
                    ..Word::default()
                });
                return Ok(None);
            }
            Parted::Stopping => {
                new.kill()?;
                return Ok(Some(Outcome::Settled));
            }
        };
        place.kept.stand_in();
        go.replaces = replaces;
        new.go(go, fence, &place.kept);
        new.stand_trial(program, before, place).map(Some)
    }

    /// Follows this daemon, which is of another version, until it is clear
    /// whether it stays. `before` comes back if it doesn't.
    fn stand_trial(
        &mut self,
        program: PathBuf,
        before: Before,
        place: &mut Place,
    ) -> io::Result<Outcome> {
        let Unwell {
            why: reason,
            missing,
        } = match self.prove(&before, place)? {
            Proved::Settled => return Ok(Outcome::Settled),
            Proved::Returned(old) => return Ok(Outcome::Returned(old)),
            Proved::Failed(unwell) => unwell,
        };
        eprintln!(
            "cagentsd supervisor: back from {}: {reason}",
            program.display()
        );
        self.kill()?;
        // It may not know what this one asked for.
        place.arguments = before.arguments;
        place.unselected = before.unselected;
        place.back = Some(Back {
            unfit: Unfit { program, reason },
            missing,
            again: before.again,
        });
        Ok(Outcome::Back)
    }

    /// Waits for `new` to be ready while this one goes on serving.
    fn await_ready(
        &mut self,
        new: &mut Self,
        place: &mut Place,
        mut health: Option<&mut TrialHealth>,
    ) -> io::Result<Warmed> {
        let deadline = Instant::now() + WARMING;
        loop {
            match hear(&mut [&mut *self, &mut *new], Some(deadline))? {
                None => return Ok(Warmed::Refused("it wasn't ready in time".into())),
                Some((0, Heard::Said(word, _))) if word.leaving => {
                    return Ok(Warmed::Without(Outcome::Settled));
                }
                Some((0, Heard::Said(mut word, changed))) => {
                    if let Some(health) = health.as_deref_mut() {
                        health.hear(&mut word);
                    }
                    if place.hears(word.serving, changed) {
                        self.served.get_or_insert_with(Instant::now);
                    }
                    if word.replace.is_some() {
                        self.tell(&Word {
                            refused: Some("another version is starting".into()),
                            ..Word::default()
                        });
                    }
                }
                Some((0, Heard::Ended(status))) => {
                    return Ok(Warmed::Without(Outcome::Died(status)));
                }
                Some((0, Heard::Silent)) => return Ok(Warmed::Silent),
                Some((_, Heard::Said(word, _))) => {
                    if let Some(why) = word.cant {
                        return Ok(Warmed::Refused(why));
                    }
                    if word.ready {
                        new.stands_by = word.stands_by;
                        return Ok(Warmed::Ready);
                    }
                }
                Some((_, Heard::Ended(status))) => {
                    if let Some(status) = status {
                        tracing::warn!(%status, "the next daemon ended before it was ready");
                        eprintln!(
                            "cagentsd supervisor: the next daemon ended before it was ready ({status})"
                        );
                    }
                    return Ok(Warmed::Refused(ended_before_ready(status)));
                }
                Some((_, Heard::Silent)) => {
                    return Ok(Warmed::Refused("it can't be heard".into()));
                }
            }
        }
    }

    /// Has this one let go for `new`, which takes `kept` with `go` by itself if
    /// this supervisor ends meanwhile.
    fn part(
        &mut self,
        new: &Self,
        go: &Go,
        kept: &Kept,
        health: Option<&mut TrialHealth>,
    ) -> io::Result<Parted> {
        // First, so that somebody hears this one whenever it lets go. One that
        // wasn't asked to when this supervisor ends goes on serving.
        if new.stands_by
            && let Err(error) = new.stand_by(self, go, kept)
        {
            eprintln!(
                "cagentsd supervisor: the next daemon can't go on without this process: {error}"
            );
        }
        self.tell(&Word {
            let_go: true,
            ..Word::default()
        });
        self.parted(health)
    }

    /// Has this one take `kept` with `go` by itself if this supervisor ends
    /// before it says so. `before` is asked to let go next.
    fn stand_by(&self, before: &Self, go: &Go, kept: &Kept) -> io::Result<()> {
        let (Some(channel), Some(line)) = (&self.channel, &before.channel) else {
            return Ok(());
        };
        SERVICE.begin(channel.0.as_fd())?;
        say_when_stopped()?;
        channel.hand_over(
            Word {
                stand_by: Some(StandBy {
                    go: go.clone(),
                    before: before.process.as_ref().map(PinnedProcess::pid),
                }),
                before: Some(line.0.as_fd().try_clone_to_owned()?),
                ..Word::default()
            },
            kept,
        )
    }

    /// Waits until this one, which was asked to let go, has ended or says that
    /// it doesn't.
    fn parted(&mut self, mut health: Option<&mut TrialHealth>) -> io::Result<Parted> {
        let deadline = Instant::now() + PARTING;
        let (mut note, mut fence) = (None, None);
        loop {
            match hear(&mut [&mut *self], Some(deadline))? {
                // It carries out the stop, however long that takes.
                Some((_, Heard::Said(word, _))) if word.leaving => return Ok(Parted::Stopping),
                Some((_, Heard::Said(mut word, _))) => {
                    if let Some(health) = health.as_deref_mut() {
                        health.hear(&mut word);
                    }
                    if let Some(why) = word.cant {
                        return Ok(Parted::Stays(why));
                    }
                    note = word.gone.or(note);
                    fence = word.fence.or(fence);
                }
                Some((_, Heard::Ended(_))) => return Ok(Parted::Gone(note, fence)),
                None | Some((_, Heard::Silent)) => return Ok(Parted::Hangs(note, fence)),
            }
        }
    }

    /// Follows a daemon of another version through its trial.
    fn prove(&mut self, before: &Before, place: &mut Place) -> io::Result<Proved> {
        let patience = if self.served.is_some() {
            trial()
        } else {
            STARTING
        };
        let mut deadline = Instant::now() + patience;
        let mut health = TrialHealth::default();
        loop {
            match hear(&mut [&mut *self], Some(deadline))? {
                Some((_, Heard::Said(mut word, changed))) => {
                    // Whoever stops it now has it stay away. The version from
                    // before is still the one that is started next.
                    if word.leaving {
                        return Ok(Proved::Settled);
                    }
                    health.hear(&mut word);
                    if let Some(unwell) = health.unwell.take() {
                        return Ok(Proved::Failed(unwell));
                    }
                    if place.hears(word.serving, changed) && self.served.is_none() {
                        self.served = Some(Instant::now());
                        deadline = Instant::now() + trial();
                    }
                    if let Some(replace) = word.replace {
                        if same_program(&replace.program, &before.program) {
                            let had_served = self.served.is_some();
                            if let Some(proved) = self.give_back(before, place, &mut health)? {
                                return Ok(proved);
                            }
                            if !had_served && self.served.is_some() {
                                deadline = Instant::now() + trial();
                            }
                            continue;
                        }
                        // It asks its own supervisor again once it is kept.
                        if health.healthy {
                            break;
                        }
                        self.tell(&Word {
                            refused: Some("this version is still starting".into()),
                            ..Word::default()
                        });
                    } else if word.keep_now && health.healthy {
                        break;
                    }
                }
                Some((_, Heard::Ended(status))) => {
                    if let Some(status) = status {
                        tracing::warn!(%status, "the new daemon ended during its trial");
                        eprintln!("cagentsd supervisor: the new daemon ended ({status})");
                    }
                    return Ok(Proved::Failed(format!("it ended{}", how(status)).into()));
                }
                Some((_, Heard::Silent)) => {
                    return Ok(Proved::Failed("it can't be heard".into()));
                }
                None if health.healthy => break,
                None if self.served.is_some() => {
                    return Ok(Proved::Failed(
                        "it didn't finish restoring your sessions".into(),
                    ));
                }
                None => return Ok(Proved::Failed("it didn't serve in time".into())),
            }
        }
        self.keep();
        Ok(Proved::Settled)
    }

    /// Hands the place back to `before` cleanly when somebody goes back during
    /// this version's trial, without selecting this version first. Returns
    /// `None` if `before` couldn't take over now and this trial goes on.
    fn give_back(
        &mut self,
        before: &Before,
        place: &mut Place,
        health: &mut TrialHealth,
    ) -> io::Result<Option<Proved>> {
        let arguments = [&[BESIDE_ANOTHER.to_owned()], &before.arguments[..]].concat();
        let mut old = match Self::start(Some(&before.program), &arguments) {
            Ok(old) => old,
            Err(error) => {
                self.tell(&Word {
                    refused: Some(format!("it can't be started ({error})")),
                    ..Word::default()
                });
                return Ok(None);
            }
        };
        match self.await_ready(&mut old, place, Some(health))? {
            Warmed::Ready => {}
            Warmed::Refused(why) => {
                old.kill()?;
                self.tell(&Word {
                    refused: Some(why),
                    ..Word::default()
                });
                return Ok(health.unwell.take().map(Proved::Failed));
            }
            Warmed::Without(Outcome::Settled) => {
                old.kill()?;
                return Ok(Some(Proved::Settled));
            }
            Warmed::Without(Outcome::Died(status)) => {
                if let Some(status) = status {
                    tracing::warn!(%status, "the new daemon ended while handing back");
                    eprintln!(
                        "cagentsd supervisor: the new daemon ended while handing back ({status})"
                    );
                }
                old.kill()?;
                return Ok(Some(Proved::Failed(
                    format!("it ended{}", how(status)).into(),
                )));
            }
            Warmed::Without(Outcome::Back | Outcome::Returned(_)) => {
                unreachable!("await_ready only returns Settled or Died")
            }
            Warmed::Silent => {
                old.kill()?;
                return Ok(Some(Proved::Failed("it can't be heard".into())));
            }
        }
        let mut go = Go {
            unselected: before.unselected,
            ..Go::default()
        };
        let (replaces, fence) = match self.part(&old, &go, &place.kept, Some(health))? {
            Parted::Gone(note, fence) => (note, fence),
            Parted::Hangs(note, fence) => {
                eprintln!("cagentsd supervisor: the daemon doesn't let go, so it is ended");
                self.kill()?;
                (note, fence)
            }
            Parted::Stays(why) => {
                old.kill()?;
                eprintln!(
                    "cagentsd supervisor: {} has to wait: {why}",
                    before.program.display()
                );
                self.tell(&Word {
                    put_off: true,
                    ..Word::default()
                });
                return Ok(health.unwell.take().map(Proved::Failed));
            }
            Parted::Stopping => {
                old.kill()?;
                return Ok(Some(Proved::Settled));
            }
        };
        place.kept.stand_in();
        place.arguments = before.arguments.clone();
        place.unselected = before.unselected;
        place.back = None;
        go.replaces = replaces;
        old.go(go, fence, &place.kept);
        Ok(Some(Proved::Returned(Box::new(old))))
    }

    /// Tells the daemon that its version stays.
    fn keep(&self) {
        self.tell(&Word {
            kept: true,
            ..Word::default()
        });
    }
}

fn same_program(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// What a daemon on trial said about its health while another version warmed up
/// or this one tried to let go.
#[derive(Default)]
struct TrialHealth {
    healthy: bool,
    unwell: Option<Unwell>,
}

impl TrialHealth {
    fn hear(&mut self, word: &mut Word) {
        self.healthy |= word.healthy;
        if self.unwell.is_none() {
            self.unwell = word.unwell.take();
        }
    }
}

/// How warming up another version went.
enum Warmed {
    Ready,
    Refused(String),
    /// The daemon it was to replace has ended or is leaving.
    Without(Outcome),
    /// The daemon it was to replace closed its channel without ending.
    Silent,
}

/// How a daemon went that was asked to let go.
enum Parted {
    /// It ended, and left these unless it came to nothing before it could.
    Gone(Option<Note>, Option<PassedFence>),
    /// It neither ends nor says that it goes on. The same, as far as it came.
    Hangs(Option<Note>, Option<PassedFence>),
    /// It couldn't, so it goes on serving.
    Stays(String),
    /// It was told to stop meanwhile, so nobody is to follow.
    Stopping,
}

/// How the trial of another version went.
enum Proved {
    /// It stays, or was told to stop.
    Settled,
    /// It gave its place back to the version from before, without being kept.
    Returned(Box<Service>),
    Failed(Unwell),
}

/// Whoever stops the daemon now stops this process. From here on it says so to
/// the daemon that stands by, and ends.
fn say_when_stopped() -> io::Result<()> {
    extern "C" fn stop(_signal: libc::c_int) {
        SERVICE.leave();
        // SAFETY: _exit is async-signal-safe and only ends this process, as the
        // signal did before.
        unsafe { libc::_exit(1) }
    }
    // SAFETY: a zeroed sigaction is valid, and the handler only does what a
    // signal handler may.
    let installed = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_sigaction = stop as *const () as libc::sighandler_t;
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut())
    };
    if installed == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn trial() -> Duration {
    std::env::var(TRIAL_ENV)
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map_or(TRIAL, Duration::from_secs)
}

/// How a daemon ended, for the end of a clause.
fn how(status: Option<ExitStatus>) -> String {
    match status {
        Some(status) if needs_newer(status) => format!(": {NEEDS_NEWER}"),
        _ => " unexpectedly".into(),
    }
}

/// Why a warming daemon ended before becoming ready.
fn ended_before_ready(status: Option<ExitStatus>) -> String {
    match status {
        Some(status) if needs_newer(status) => {
            format!("it ended before it was ready: {NEEDS_NEWER}")
        }
        _ => "it ended before it was ready".into(),
    }
}

const NEEDS_NEWER: &str = "only a newer version can use what is saved here";

fn needs_newer(status: ExitStatus) -> bool {
    status.code() == Some(daemon::NEWER_STORE_EXIT.into())
}

/// Whether, and since when, a supervisor watches over a starting daemon.
#[derive(Default)]
pub enum Supervision {
    /// It is on its own.
    #[default]
    None,
    /// It starts a supervisor once it serves.
    Wanted,
    /// Its supervisor started it, in the place of one that ended.
    After(Box<Successor>),
}

/// The place of a daemon that ended, for the one that takes it.
pub struct Successor {
    channel: Channel,
    kept: Kept,
    go: Go,
    /// Until this daemon has it as its own.
    fence: Option<PassedFence>,
    /// It goes on without its supervisor, which would have said so if both were
    /// told to stop.
    stands_by: bool,
    change: Change,
}

/// When what a change of daemons waits for happened, on one clock. The daemon
/// that takes the place keeps it, so that it is there whichever version left.
struct Change {
    /// The wait for its program before it was ready.
    reading: Option<Reading>,
    /// This process ran.
    began: Instant,
    /// It said that it is ready, and waited.
    ready: Instant,
    /// The one before it was about to be asked to let go.
    asked: Option<Instant>,
    /// The process of the one before it had ended, all of its threads
    /// included. One that waits for the disk ends only once that is done.
    ended: Option<Instant>,
    /// This one was given the place.
    placed: Instant,
    /// Pages this process had read from the disk when it was ready. A page that
    /// is already on its way isn't counted, though it is waited for: that none
    /// were added since doesn't show that the disk was quick.
    disk_faults: Option<u64>,
}

impl Change {
    /// Says how long ago each was, so that the time of this line places them
    /// among the lines of the daemon before.
    fn tell(&self) {
        let ago = |then: Instant| then.elapsed().as_millis() as u64;
        tracing::info!(
            read_wait_ms = self
                .reading
                .as_ref()
                .map(|read| read.waited.as_millis() as u64),
            unread_pages = self.reading.as_ref().and_then(|read| read.unread),
            still_unread_pages = self.reading.as_ref().and_then(|read| read.missing),
            began_ms = ago(self.began),
            waiting_ms = ago(self.ready),
            asked_ms = self.asked.map(ago),
            ended_ms = self.ended.map(ago),
            placed_ms = ago(self.placed),
            disk_faults = disk_faults()
                .zip(self.disk_faults)
                .map(|(now, then)| now.saturating_sub(then)),
            "how long ago each step of the change of daemons was"
        );
    }
}

/// How many pages this process has had read from the disk. See [`Change`].
fn disk_faults() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: the call fills the whole struct when it succeeds.
    unsafe {
        (libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) == 0)
            .then(|| usage.assume_init().ru_majflt as u64)
    }
}

impl Supervision {
    /// For a daemon that was started by anything but a supervisor.
    pub fn from_environment() -> Self {
        if std::env::var_os(SUPERVISOR_ENV).is_none_or(|value| value != "off") {
            Self::Wanted
        } else {
            Self::None
        }
    }

    /// For a daemon that was started with [`SUPERVISED`]. Waits until the one
    /// before it has ended. With `beside_another` that is a version which goes
    /// on serving if this one was taken back since it was offered. `began` is
    /// when this process ran. Call from the single-threaded entry point.
    pub fn from_supervisor(beside_another: bool, began: Instant) -> io::Result<Self> {
        daemon::seal_inherited_descriptors()?;
        let channel = Channel::from_stdin()?;
        warm_up();
        if beside_another && let Some(why) = crate::host::next_version::taken_back_meanwhile(ASKING)
        {
            channel.say(&Word {
                cant: Some(why.clone()),
                ..Word::default()
            })?;
            return Err(io::Error::other(why));
        }
        crate::process::set_name(DAEMON_NAME);
        if beside_another {
            // It may have to go on without the supervisor from the moment the
            // one before it is asked to let go, and hears itself what happens
            // to either.
            end_with_parent(false)?;
        }
        // Nobody waits for this one while the one before it serves. After a
        // crash clients do, so that start doesn't wait.
        let reading = beside_another.then(|| Reading::wait(began));
        channel.say(&Word {
            ready: true,
            stands_by: true,
            ..Word::default()
        })?;
        let ready = Instant::now();
        let faults_when_ready = disk_faults();
        let (mut asked_at, mut ended_at) = (None, None);
        let mut stands_by = false;
        let mut stand_by: Option<(Go, io::Result<Service>, Option<Kept>)> = None;
        let (word, kept) = loop {
            if ended_at.is_none()
                && let Some((_, Ok(before), _)) = &stand_by
                && before.ends_before_word_from(&channel)
            {
                ended_at = Some(Instant::now());
            }
            match channel.receive() {
                Ok((mut word, kept)) => {
                    if let Some(asked) = word.stand_by.take() {
                        // Its number is sure to be its own only as long as the
                        // supervisor lives.
                        let before = Service::letting_go(word.before.take(), asked.before);
                        stand_by = Some((asked.go, before, kept));
                        stands_by = true;
                        asked_at = Some(Instant::now());
                    } else if word.leaving || word.go.is_some() {
                        break (word, kept);
                    }
                }
                Err(error) => {
                    let (go, before, kept) = stand_by.ok_or(error)?;
                    let word = go.alone(&mut before?)?;
                    ended_at.get_or_insert_with(Instant::now);
                    if let Some(kept) = &kept {
                        // The lease named the supervisor or the one before.
                        kept.stand_in();
                    }
                    break (word, kept);
                }
            }
        };
        if word.leaving {
            return Err(io::Error::other(
                "the daemon was told to stop before it had the place",
            ));
        }
        let (Some(go), Some(kept)) = (word.go, kept) else {
            return Err(invalid("the supervisor didn't say what to go on with"));
        };
        let change = Change {
            reading,
            began,
            ready,
            asked: asked_at,
            ended: ended_at,
            placed: Instant::now(),
            disk_faults: faults_when_ready,
        };
        // From here on, being told to stop also means that no other is started.
        daemon::install_signal_handlers()?;
        // If this start fails, the next one goes on with the same.
        SERVICE.begin(channel.0.as_fd())?;
        Ok(Self::After(Box::new(Successor {
            channel,
            kept,
            go,
            fence: word.fence,
            stands_by,
            change,
        })))
    }

    /// The launch fence, if the daemon before this one passed it on.
    pub(crate) fn take_fence(&mut self) -> Option<PassedFence> {
        match self {
            Self::After(successor) => successor.fence.take(),
            Self::None | Self::Wanted => None,
        }
    }

    pub(crate) fn successor(&self) -> Option<&Successor> {
        match self {
            Self::After(successor) => Some(successor),
            Self::None | Self::Wanted => None,
        }
    }

    /// The daemon serves, so from now on it is started again when it ends
    /// unasked, and can be replaced.
    pub(crate) fn serve(
        self,
        listener: &UnixListener,
        lease: &HostLease,
        duties: Duties,
    ) -> Option<Supervised> {
        let channel = match self {
            Self::None => return None,
            Self::Wanted if SERVICE.leaving() => return None,
            Self::Wanted => {
                duties.line.change().supervised = true;
                None
            }
            Self::After(successor) => {
                duties.line.follow(&successor.go);
                // The next supervisor is started at once if this one has ended.
                Some(successor.channel).filter(|channel| !channel.ended().unwrap_or(true))
            }
        };
        let line = Arc::clone(&duties.line);
        let begun = (|| {
            let kept = Kept {
                listener: listener.try_clone()?,
                lock: lease.copy()?,
            };
            let (watching, ended) = mpsc::channel();
            thread::Builder::new()
                .name("cagents-supervisor".into())
                .spawn(move || {
                    keep_supervised(&duties, &kept, channel);
                    // The lease and the listener are only the daemon's own
                    // again once these copies are closed too.
                    drop((kept, watching));
                })?;
            Ok::<_, io::Error>(Supervised { ended })
        })();
        begun
            .inspect_err(|error| {
                SERVICE.end();
                line.stay_alone();
                tracing::warn!(%error, "this daemon has no supervisor; if it ends unasked, it won't come back by itself");
            })
            .ok()
    }
}

/// Has the kernel begin to read this program ahead, so that less has to come
/// from the disk once clients wait. It doesn't wait for that, and Linux reads
/// no more than the first few megabytes for it. [`Reading::wait`] has the rest
/// read where there is time.
fn warm_up() {
    #[cfg(target_os = "linux")]
    if let Ok(image) = File::open("/proc/self/exe") {
        // SAFETY: posix_fadvise takes scalar arguments and a live descriptor.
        unsafe { libc::posix_fadvise(image.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED) };
    }
}

/// How long this process waited for its own program to be read.
struct Reading {
    waited: Duration,
    /// Pages that weren't in memory as the wait began. `None` if the system
    /// doesn't say.
    unread: Option<usize>,
    /// Pages that still weren't as it ended.
    missing: Option<usize>,
}

impl Reading {
    /// Has the whole program read and waits for that, but no longer than
    /// [`READING`] or until [`READ_BY`] after `began`. It never reads itself.
    /// Asking can take a moment too when the disk has much to do, so it asks
    /// for little at a time. Whatever goes wrong only ends the wait.
    fn wait(began: Instant) -> Self {
        let started = Instant::now();
        let deadline = (started + READING).min(began + READ_BY);
        let (mut own, mut unread) = (OwnProgram::open(), None);
        until_read(deadline, || {
            let own = own.as_mut()?;
            let missing = own.missing()?;
            unread.get_or_insert(missing);
            if missing > 0 {
                own.ask(deadline);
            }
            Some(missing)
        });
        Self {
            waited: started.elapsed(),
            unread,
            // Looked at anew: the last look came before the last requests.
            missing: own.as_mut().and_then(OwnProgram::missing),
        }
    }
}

/// Asks `missing` again and again until nothing is, it can't say, or the
/// `deadline` has passed, and returns what it said last.
fn until_read(deadline: Instant, mut missing: impl FnMut() -> Option<usize>) -> Option<usize> {
    loop {
        let left = missing()?;
        let time = deadline.saturating_duration_since(Instant::now());
        if left == 0 || time.is_zero() {
            return Some(left);
        }
        thread::sleep(LOOK.min(time));
    }
}

/// This process's whole program file, mapped but never touched.
#[cfg(target_os = "linux")]
struct OwnProgram {
    file: File,
    at: std::ptr::NonNull<u8>,
    length: usize,
    page: usize,
    /// All pages before this one were in memory at the last look.
    from: usize,
    /// A byte for each page from there on, whose lowest bit says whether the
    /// page is in memory.
    resident: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl OwnProgram {
    /// Linux cuts a request for more than the disk's read-ahead short without
    /// saying so. This is the least that any disk has by default.
    const PIECE: usize = 128 * 1024;

    fn open() -> Option<Self> {
        Self::map(File::open("/proc/self/exe").ok()?)
    }

    fn map(file: File) -> Option<Self> {
        let length = usize::try_from(file.metadata().ok()?.len()).ok()?;
        // SAFETY: sysconf takes a scalar and reads no memory of ours.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        // SAFETY: a new mapping of a live descriptor, at a place the kernel
        // picks. An empty file is refused.
        let at = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if at == libc::MAP_FAILED {
            return None;
        }
        Some(Self {
            file,
            at: std::ptr::NonNull::new(at.cast())?,
            length,
            page,
            from: 0,
            resident: vec![0; length.div_ceil(page)],
        })
    }

    /// How many of its pages aren't in memory. The kernel calls them all
    /// present for a file that this user neither owns nor may write.
    fn missing(&mut self) -> Option<usize> {
        let before = self.from * self.page;
        if before >= self.length {
            return Some(0);
        }
        // SAFETY: the rest of the mapping is this value's own, `before` is
        // less than its length and at a page's start, and there is a byte for
        // each page from there on.
        let said = unsafe {
            libc::mincore(
                self.at.as_ptr().add(before).cast(),
                self.length - before,
                self.resident.as_mut_ptr(),
            )
        };
        if said != 0 {
            return None;
        }
        let read = self
            .resident
            .iter()
            .take_while(|page| **page & 1 == 1)
            .count();
        self.resident.drain(..read);
        self.from += read;
        Some(self.resident.iter().filter(|page| **page & 1 == 0).count())
    }

    /// Asks for every piece in which a page was missing, until `deadline`.
    fn ask(&self, deadline: Instant) {
        let pages = (Self::PIECE / self.page).max(1);
        for (index, piece) in self.resident.chunks(pages).enumerate() {
            if piece.iter().all(|page| page & 1 == 1) {
                continue;
            }
            if Instant::now() >= deadline {
                return;
            }
            let at = (self.from + index * pages) * self.page;
            // SAFETY: posix_fadvise takes scalar arguments and a live
            // descriptor.
            unsafe {
                libc::posix_fadvise(
                    self.file.as_raw_fd(),
                    at as libc::off_t,
                    (piece.len() * self.page) as libc::off_t,
                    libc::POSIX_FADV_WILLNEED,
                )
            };
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for OwnProgram {
    fn drop(&mut self) {
        // SAFETY: nothing else has the mapping, and nothing refers into it.
        unsafe { libc::munmap(self.at.as_ptr().cast(), self.length) };
    }
}

/// Elsewhere nothing is read ahead, so there is nothing to wait for.
#[cfg(not(target_os = "linux"))]
struct OwnProgram;

#[cfg(not(target_os = "linux"))]
impl OwnProgram {
    fn open() -> Option<Self> {
        None
    }

    fn missing(&mut self) -> Option<usize> {
        None
    }

    fn ask(&self, _deadline: Instant) {}
}

impl Go {
    /// Waits in the supervisor's stead for the daemon `before` this one to end,
    /// and returns what the supervisor would have said then. That daemon goes
    /// on and starts another supervisor if this process ends instead.
    fn alone(self, before: &mut Service) -> io::Result<Word> {
        let (replaces, fence) = match before.parted(None)? {
            Parted::Gone(note, fence) => (note, fence),
            // It has let go, and only its end takes long.
            Parted::Hangs(note @ Some(_), fence) => {
                before.kill()?;
                (note, fence)
            }
            Parted::Hangs(None, _) => {
                return Err(io::Error::other(
                    "the supervisor ended, and the daemon before this one doesn't let go",
                ));
            }
            Parted::Stays(why) => {
                return Err(io::Error::other(format!(
                    "the supervisor ended, and the daemon before this one goes on: {why}"
                )));
            }
            Parted::Stopping => {
                return Err(io::Error::other(
                    "the daemon before this one was told to stop",
                ));
            }
        };
        eprintln!("cagentsd: the supervisor ended before it said so; going on without it");
        Ok(Word {
            go: Some(Self { replaces, ..self }),
            fence,
            ..Word::default()
        })
    }
}

/// What a daemon that was started in the place of another looks for.
pub(crate) enum Expected {
    /// It is on trial, and healthy once all that goes on here. `None` if the
    /// daemon before it ended without a word: then that is whatever lives.
    ByTrial(Option<Note>),
    /// It came back. If this doesn't go on here either, the version that
    /// waited for it in vain wasn't at fault.
    InDoubt(Note),
}

impl Successor {
    /// Whether its supervisor lives, which starts another if this one ends.
    pub(crate) fn has_supervisor(&self) -> bool {
        !self.channel.ended().unwrap_or(false)
    }

    /// Whether the one before it comes back if this one doesn't do.
    pub(crate) fn on_trial(&self) -> bool {
        self.go.trial.is_some()
    }

    /// Verify that the supervisor-handed lease descriptor owns the runtime's
    /// daemon lock and records a prior live daemon session.
    #[cfg(target_os = "macos")]
    pub(crate) fn validate_lease(&self, paths: &RuntimePaths) -> io::Result<()> {
        daemon::lease_handoff::validate_supervised_lease(&self.kept.lock, paths)
            .map_err(io::Error::other)
    }

    pub(crate) fn expects(&self) -> Option<Expected> {
        if self.go.trial.is_some() {
            return Some(Expected::ByTrial(self.go.replaces.clone()));
        }
        let back = self.go.back.as_ref().filter(|back| back.in_doubt())?;
        Some(Expected::InDoubt(back.missing.clone()))
    }

    pub(crate) fn acquire(
        &self,
        paths: &RuntimePaths,
        proof: &crate::model::HostSessionProof,
    ) -> Result<HostLease, daemon::PlatformError> {
        if self.go.replaces.is_some() {
            tracing::info!("the daemon before this one let go; this one takes its place");
        } else if self.go.trial.is_some() {
            tracing::warn!(
                "the daemon before this one ended without letting go; this one takes its place"
            );
        } else if let Some(Back {
            unfit: Unfit { program, reason },
            ..
        }) = &self.go.back
        {
            tracing::warn!(
                program = %program.display(),
                %reason,
                deaths = self.go.deaths,
                ended = self.go.ended.as_deref().unwrap_or("unknown"),
                "another version didn't do; this one is back"
            );
        } else if let Some(Instead { reason, .. }) = &self.go.instead {
            tracing::warn!(
                %reason,
                "the version from before can't go on; this one does, though it didn't do"
            );
        } else {
            tracing::warn!(
                deaths = self.go.deaths,
                ended = self.go.ended.as_deref().unwrap_or("unknown"),
                "the daemon before this one ended unasked; this one takes its place"
            );
        }
        self.change.tell();
        let lease = HostLease::acquire_again(paths, proof, self.kept.lock.try_clone()?)?;
        // The lease names this daemon now. If the supervisor ends from here on,
        // the daemon starts another.
        end_with_parent(false)?;
        // Until now, whoever stopped the daemon stopped the supervisor.
        let stopped = if self.stands_by {
            self.channel.says_to_leave()?
        } else {
            self.channel.ended()?
        };
        if stopped || daemon::termination_requested() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "the daemon was told to stop before it served",
            )
            .into());
        }
        Ok(lease)
    }

    /// The listener clients may already be waiting at, or what `bind` answers
    /// if nobody can find that one any more. The caller holds the lease.
    pub(crate) fn listener(
        &self,
        paths: &RuntimePaths,
        bind: impl FnOnce() -> io::Result<UnixListener>,
    ) -> io::Result<UnixListener> {
        if let Some(listener) = self.kept_listener(paths)? {
            return Ok(listener);
        }
        let listener = bind()?;
        // If this start fails, the next one goes on with the new listener.
        let kept = Kept {
            listener: listener.try_clone()?,
            lock: self.kept.lock.try_clone()?,
        };
        if let Err(error) = self.channel.hand_over(Word::default(), &kept) {
            tracing::warn!(%error, "the supervisor doesn't have the new listener");
        }
        Ok(listener)
    }

    fn kept_listener(&self, paths: &RuntimePaths) -> io::Result<Option<UnixListener>> {
        use std::os::unix::fs::FileTypeExt;

        match fs::symlink_metadata(&paths.socket) {
            Ok(named) if named.file_type().is_socket() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        // A client checks that the process it reaches is the one the lease
        // names, and the kernel names whoever listened last.
        // SAFETY: listen takes scalar arguments on a descriptor this borrows.
        if unsafe { libc::listen(self.kept.listener.as_raw_fd(), libc::SOMAXCONN) } == -1 {
            let error = io::Error::last_os_error();
            tracing::warn!(%error, "the kept listener doesn't listen any more; binding another");
            fs::remove_file(&paths.socket)?;
            return Ok(None);
        }
        self.kept.listener.set_nonblocking(true)?;
        self.kept.listener.try_clone().map(Some)
    }
}

/// What came of a daemon's letting go.
pub(crate) enum LetGo {
    /// It has. Its process has to end now, and the next one goes on with the
    /// launch fence.
    Done(Note, PassedFence),
    /// It can't now, and why. It goes on serving.
    Cant(String),
    /// It is stopping, so nobody is to follow.
    Stopping,
}

/// What the daemon does for its supervisor while it serves.
pub(crate) struct Duties {
    /// What the next daemon needs of this one's own arguments.
    pub arguments: Vec<String>,
    pub line: Arc<Line>,
    /// Lets go of everything for the daemon that takes this one's place.
    pub part: Box<dyn Fn() -> LetGo + Send>,
    /// This version has passed its trial.
    pub kept: Box<dyn Fn() + Send>,
}

/// What the daemon says to its supervisor while it serves.
#[derive(Default)]
pub(crate) struct Line {
    state: Mutex<LineState>,
    /// Hears that something here is different.
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

/// Holds what is about to be another, and says so when it is let go of.
struct Changing<'a> {
    state: MutexGuard<'a, LineState>,
    line: &'a Line,
}

impl Deref for Changing<'_> {
    type Target = LineState;

    fn deref(&self) -> &LineState {
        &self.state
    }
}

impl DerefMut for Changing<'_> {
    fn deref_mut(&mut self) -> &mut LineState {
        &mut self.state
    }
}

impl Drop for Changing<'_> {
    fn drop(&mut self) {
        self.line.say_so();
    }
}

#[derive(Default)]
struct LineState {
    /// `None` while there is no supervisor, also between one and the next.
    channel: Option<Channel>,
    /// The program that is to take this daemon's place, until the supervisor
    /// has answered. A supervisor that ends meanwhile leaves it to the next.
    wanted: Option<Replace>,
    /// The last program that was to take this one's place and didn't.
    unfit: Option<Unfit>,
    /// The same, while it isn't clear whether that was its fault.
    doubted: Option<Unfit>,
    /// A version that was excused from doubt, so a put-off retry still marks it
    /// as tried again rather than looping forever.
    excused: Option<PathBuf>,
    /// The last program whose replacement was explicitly put off before hand-off
    /// (for example because an installer held the launch fence), so the try
    /// counter does not charge put-offs.
    put_off: Option<PathBuf>,
    /// Asked for while this daemon is on trial. Its turn comes once this one is
    /// healthy.
    after_trial: Option<PathBuf>,
    /// Somebody wants this version selected as soon as it is healthy, rather
    /// than waiting for the rest of its trial minute.
    keep_after_trial: bool,
    /// While this daemon is on trial.
    trial: Option<Trial>,
    /// Those before this one that ended soon, until it has lived longer.
    deaths: Option<Dying>,
    instead: Option<Instead>,
    /// Supervisors are started for this daemon, the next one as each ends. No
    /// other program takes its place otherwise.
    supervised: bool,
    /// This daemon's start is finished.
    started: bool,
    /// This version stays, but another one is still what starts.
    unselected: bool,
    /// Somebody sees to that, or has done so.
    selecting: bool,
}

/// Several daemons in a row ended soon after their start.
struct Dying {
    times: u32,
    /// When the one that runs has lived long enough to have ended the row.
    until: Instant,
}

/// How this daemon does in the place of another version.
struct Trial {
    before: Before,
    /// A supervisor that can't be told yet hears it first.
    found: Option<Found>,
}

enum Found {
    Healthy,
    Unwell(Unwell),
}

impl Found {
    fn word(&self) -> Word {
        match self {
            Self::Healthy => Word {
                healthy: true,
                ..Word::default()
            },
            Self::Unwell(unwell) => Word {
                unwell: Some(unwell.clone()),
                ..Word::default()
            },
        }
    }
}

impl Trial {
    fn is_healthy(&self) -> bool {
        matches!(self.found, Some(Found::Healthy))
    }
}

/// What another version left to the one on trial in its place.
pub(crate) struct OnTrial {
    /// The program that comes back if this one doesn't do.
    pub before: PathBuf,
    /// Everything that one had in hand goes on here.
    pub healthy: bool,
}

/// Why no other program takes the place of a daemon that is on its own.
const ALONE: &str = "what starts it ended again and again";

/// Why another program can't be asked for just now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CantReplace {
    /// This daemon has no supervisor.
    Unsupervised,
    /// Another program is starting to take its place or just failed to.
    Underway,
}

impl LineState {
    /// The program that is starting to take this daemon's place, or whose
    /// attempt isn't settled.
    fn underway(&self) -> Option<&PathBuf> {
        let wanted = self.wanted.as_ref().map(|replace| &replace.program);
        wanted.or(self.doubted.as_ref().map(|unfit| &unfit.program))
    }

    fn want(&mut self, replace: Replace) {
        self.after_trial = None;
        self.keep_after_trial = false;
        self.put_off = None;
        if !self.supervised {
            self.unfit = Some(Unfit {
                program: replace.program,
                reason: ALONE.into(),
            });
            return;
        }
        if let Some(channel) = &self.channel {
            // One that can't hear it ends, and the next one is told.
            let _ = channel.say(&Word {
                replace: Some(replace.clone()),
                ..Word::default()
            });
        }
        self.wanted = Some(replace);
    }

    /// Keeps what was found of this daemon's trial, and says it if there is
    /// somebody to hear it. Returns whether this daemon is on trial.
    fn find(&mut self, found: Found) -> bool {
        let Some(trial) = &mut self.trial else {
            return false;
        };
        if matches!(trial.found, Some(Found::Unwell(_))) {
            return true;
        }
        if matches!(found, Found::Unwell(_)) {
            self.keep_after_trial = false;
        }
        if let Some(channel) = &self.channel
            && let Err(error) = channel.say(&found.word())
        {
            tracing::warn!(%error, "the daemon's supervisor can't be told how it is");
        }
        trial.found = Some(found);
        true
    }
}

impl Line {
    fn lock(&self) -> MutexGuard<'_, LineState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn change(&self) -> Changing<'_> {
        Changing {
            state: self.lock(),
            line: self,
        }
    }

    /// Has `changed` called whenever one of the answers below may be another.
    /// It must not ask for them itself.
    pub(crate) fn tell(&self, changed: impl Fn() + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(changed));
    }

    fn say_so(&self) {
        if let Some(changed) = self.changed.get() {
            changed();
        }
    }

    /// Whether another daemon can take this one's place.
    pub(crate) fn is_kept(&self) -> bool {
        self.lock().supervised
    }

    /// This daemon's start is finished, so from now on it counts as one that
    /// can.
    pub(crate) fn started(&self) {
        let mut state = self.lock();
        state.started = true;
        if let Some(channel) = &state.channel {
            // One that can't hear it ends, and the next one is told.
            let _ = channel.say(&Word {
                started: true,
                ..Word::default()
            });
        }
    }

    /// Whether [`Self::replace`] would accept `program` right now without
    /// mutating state.
    pub(crate) fn can_replace(&self, program: &Path) -> Result<(), CantReplace> {
        let state = self.lock();
        if !state.supervised {
            return Err(CantReplace::Unsupervised);
        }
        if let Some(underway) = state.underway()
            && !same_program(underway, program)
        {
            return Err(CantReplace::Underway);
        }
        Ok(())
    }

    /// Has `program` take this daemon's place, which goes on serving until
    /// that one is ready. A daemon on trial has to be healthy first. Between
    /// two supervisors, the next one is told.
    pub(crate) fn replace(&self, program: PathBuf) -> Result<(), CantReplace> {
        let mut state = self.lock();
        if !state.supervised {
            return Err(CantReplace::Unsupervised);
        }
        if let Some(underway) = state.underway() {
            return if same_program(underway, &program) {
                Ok(())
            } else {
                Err(CantReplace::Underway)
            };
        }
        if state
            .trial
            .as_ref()
            .is_some_and(|own| !own.is_healthy() && !same_program(&own.before.program, &program))
        {
            state.keep_after_trial = false;
            state.after_trial = Some(program);
            self.say_so();
            return Ok(());
        }
        state.unfit = None;
        let again = state.excused.as_deref() == Some(program.as_path());
        state.want(Replace { program, again });
        self.say_so();
        Ok(())
    }

    /// Ends the trial early once this version is healthy so it becomes the
    /// selected version right away, for a second update pressed during the
    /// first minute.
    pub(crate) fn keep_now(&self) {
        let mut state = self.lock();
        if state.underway().is_some() || state.after_trial.is_some() {
            return;
        }
        let Some(trial) = &state.trial else {
            return;
        };
        if matches!(trial.found, Some(Found::Unwell(_))) {
            return;
        }
        let healthy = trial.is_healthy();
        state.keep_after_trial = true;
        if healthy && let Some(channel) = &state.channel {
            let _ = channel.say(&Word {
                keep_now: true,
                ..Word::default()
            });
        }
    }

    /// The program that is to take this daemon's place.
    pub(crate) fn wanted(&self) -> Option<PathBuf> {
        let state = self.lock();
        state.underway().or(state.after_trial.as_ref()).cloned()
    }

    /// The last program that was to take this daemon's place and didn't, until
    /// another is asked for.
    pub(crate) fn unfit(&self) -> Option<Unfit> {
        self.lock().unfit.clone()
    }

    /// The program currently in doubt, if this daemon returned to verify
    /// whether missing work was its own fault.
    pub(crate) fn doubted_program(&self) -> Option<PathBuf> {
        self.lock()
            .doubted
            .as_ref()
            .map(|unfit| unfit.program.clone())
    }

    /// Whether `program` was already excused in this daemon run, so a `put_off`
    /// retry does not count a second automatic try.
    pub(crate) fn is_excused(&self, program: &Path) -> bool {
        self.lock()
            .excused
            .as_deref()
            .is_some_and(|excused| same_program(excused, program))
    }

    /// Returns and clears the program whose replacement was last put off before
    /// hand-off, if any.
    pub(crate) fn take_put_off(&self) -> Option<PathBuf> {
        self.lock().put_off.take()
    }

    /// How this daemon does while it is on trial.
    pub(crate) fn trial(&self) -> Option<OnTrial> {
        let state = self.lock();
        let trial = state.trial.as_ref()?;
        Some(OnTrial {
            before: trial.before.program.clone(),
            healthy: trial.is_healthy(),
        })
    }

    /// What a person should know of this daemon's start, as a sentence.
    pub(crate) fn trouble(&self) -> Option<String> {
        let state = self.lock();
        if let Some(dying) = &state.deaths
            && Instant::now() < dying.until
        {
            return Some(format!(
                "It ended unexpectedly {} times in a row and was started again each time",
                dying.times
            ));
        }
        let Instead { reason, .. } = state.instead.as_ref()?;
        Some(format!(
            "This version goes on although {reason}, because the one from before doesn't start any more"
        ))
    }

    /// Goes on with what the start of this daemon says about others.
    fn follow(&self, go: &Go) {
        let mut state = self.change();
        state.supervised = true;
        state.excused = None;
        state.deaths = (go.deaths >= TOLD_FROM).then(|| Dying {
            times: go.deaths,
            until: Instant::now() + SOON,
        });
        if let Some(back) = &go.back {
            let place = if back.in_doubt() {
                &mut state.doubted
            } else {
                &mut state.unfit
            };
            *place = Some(back.unfit.clone());
        }
        state.instead = go.instead.clone();
        state.unselected = go.unselected;
        state.keep_after_trial = false;
        state.trial = go.trial.clone().map(|before| Trial {
            before,
            found: None,
        });
    }

    /// Everything the daemon before this one had in hand goes on.
    pub(crate) fn healthy(&self) {
        let mut state = self.change();
        state.find(Found::Healthy);
        if state.trial.as_ref().is_some_and(Trial::is_healthy) && state.underway().is_none() {
            if let Some(program) = state.after_trial.take() {
                state.want(Replace {
                    program,
                    again: false,
                });
            } else if state.keep_after_trial
                && let Some(channel) = &state.channel
            {
                let _ = channel.say(&Word {
                    keep_now: true,
                    ..Word::default()
                });
            }
        }
    }

    /// Something doesn't go on, so the version from before is to come back,
    /// whatever is found later. Returns whether this one is on trial.
    pub(crate) fn unwell(&self, unwell: Unwell) -> bool {
        self.change().find(Found::Unwell(unwell))
    }

    /// What the other version waited for in vain goes on here.
    pub(crate) fn blame(&self) {
        let mut state = self.change();
        state.unfit = state.doubted.take();
    }

    /// What the other version waited for in vain doesn't go on here either. It
    /// gets another chance, and won't be asked for that again.
    pub(crate) fn excuse(&self) {
        let mut state = self.change();
        let Some(Unfit { program, reason }) = state.doubted.take() else {
            return;
        };
        tracing::warn!(
            program = %program.display(),
            %reason,
            "the other version wasn't at fault, so it is tried again"
        );
        state.excused = Some(program.clone());
        state.want(Replace {
            program,
            again: true,
        });
    }

    /// This version stays, and is one like any other.
    fn kept(&self) {
        let mut state = self.change();
        state.instead = None;
        state.trial = None;
        state.excused = None;
        state.keep_after_trial = false;
        state.unselected = true;
    }

    /// Whether this version is still to be selected and nobody sees to it yet.
    /// Whoever hears so does, and says when it is [`selected`](Self::selected).
    fn select(&self) -> bool {
        let mut state = self.lock();
        state.unselected && !std::mem::replace(&mut state.selecting, true)
    }

    /// This version is what starts from now on, or somebody chose another one
    /// meanwhile. Should this daemon end before that, the next one sees to it.
    pub(crate) fn selected(&self) {
        let mut state = self.change();
        state.unselected = false;
        if let Some(channel) = &state.channel {
            let _ = channel.say(&Word {
                selected: true,
                ..Word::default()
            });
        }
    }

    /// Whether this version stays once it has served for as long as a trial
    /// takes.
    fn stays(&self) -> bool {
        let state = self.lock();
        state.trial.as_ref().is_some_and(Trial::is_healthy)
            || state
                .instead
                .as_ref()
                .is_some_and(|instead| instead.for_good)
    }

    /// Whether it isn't clear yet how this daemon's trial goes.
    fn is_proving(&self) -> bool {
        let state = self.lock();
        state.trial.as_ref().is_some_and(|own| own.found.is_none())
    }

    /// No supervisor is started any more, so no other program takes this
    /// daemon's place either.
    fn stay_alone(&self) {
        let mut state = self.change();
        state.supervised = false;
        state.excused = None;
        state.keep_after_trial = false;
        let wanted = state.wanted.take().map(|replace| replace.program);
        if let Some(program) = state.after_trial.take().or(wanted) {
            state.unfit = Some(Unfit {
                program,
                reason: ALONE.into(),
            });
        }
    }

    /// What the next supervisor needs to know.
    fn serving(&self, arguments: &[String]) -> Serving {
        let state = self.lock();
        Serving {
            arguments: arguments.to_vec(),
            trial: state.trial.as_ref().map(|trial| trial.before.clone()),
            instead: state.instead.clone(),
            unselected: state.unselected,
        }
    }

    fn begin(&self, channel: &Channel) -> io::Result<()> {
        let mut state = self.lock();
        let own = Channel(channel.0.try_clone()?);
        // It may have been selected since the supervisor heard that it wasn't.
        let selected = state.selecting && !state.unselected;
        if state.started || selected {
            own.say(&Word {
                started: state.started,
                selected,
                ..Word::default()
            })?;
        }
        if let Some(found) = state.trial.as_ref().and_then(|trial| trial.found.as_ref()) {
            own.say(&found.word())?;
        }
        if let Some(replace) = &state.wanted {
            own.say(&Word {
                replace: Some(replace.clone()),
                ..Word::default()
            })?;
        }
        if state.keep_after_trial
            && state.underway().is_none()
            && state.trial.as_ref().is_some_and(Trial::is_healthy)
        {
            own.say(&Word {
                keep_now: true,
                ..Word::default()
            })?;
        }
        state.channel = Some(own);
        Ok(())
    }

    fn end(&self) {
        self.lock().channel = None;
    }

    fn answer(&self, reason: String) {
        let mut state = self.change();
        if let Some(Replace { program, .. }) = state.wanted.take() {
            tracing::warn!(program = %program.display(), %reason, "another version doesn't take this daemon's place");
            state.excused = None;
            state.put_off = None;
            state.unfit = Some(Unfit { program, reason });
        }
    }

    /// Forgets the program that was to take this daemon's place. Whoever still
    /// wants it asks again.
    fn put_off(&self) {
        let mut state = self.change();
        if let Some(Replace { program, .. }) = state.wanted.take() {
            state.put_off = Some(program);
        }
    }
}

#[cfg(test)]
impl Line {
    /// This daemon is on trial in the place of `before`, if any.
    pub(crate) fn is_after(&self, before: Option<PathBuf>) {
        let mut state = self.change();
        state.supervised = true;
        state.trial = before.map(|program| Trial {
            before: Before {
                program,
                ..Before::default()
            },
            found: None,
        });
    }

    /// What was to take this one's place doesn't.
    pub(crate) fn fails(&self, reason: &str) {
        self.answer(reason.to_owned());
    }

    pub(crate) fn has_no_supervisor(&self) {
        self.stay_alone();
    }

    pub(crate) fn keep_requested(&self) -> bool {
        self.lock().keep_after_trial
    }

    /// Simulates the supervisor putting off the pending replacement.
    pub(crate) fn is_put_off(&self) {
        self.put_off();
    }

    /// Clears the pending replacement without marking it put off, simulating a
    /// daemon restart that lost the in-memory replacement attempt.
    pub(crate) fn clear_wanted_for_test(&self) {
        self.change().wanted = None;
    }

    /// Marks `program` as excused in this daemon for tests.
    pub(crate) fn is_excused_for_test(&self, program: PathBuf) {
        self.change().excused = Some(program);
    }
}

/// Held while the daemon runs. Dropping it when the daemon is leaving waits for
/// the supervisor to have let go of the lease and the listener.
pub(crate) struct Supervised {
    ended: mpsc::Receiver<()>,
}

impl Drop for Supervised {
    fn drop(&mut self) {
        if SERVICE.leaving()
            && self.ended.recv_timeout(LETTING_GO) == Err(mpsc::RecvTimeoutError::Timeout)
        {
            tracing::warn!("the supervisor hasn't let go of this daemon's place");
        }
    }
}

/// Tells the supervisor that the daemon serves, and starts one whenever there
/// is none, until the daemon is leaving.
fn keep_supervised(duties: &Duties, kept: &Kept, mut channel: Option<Channel>) {
    let mut ended_soon = 0;
    let served = Instant::now();
    loop {
        let started = Instant::now();
        let ended = stay_supervised(duties, kept, channel.take());
        duties.line.end();
        if SERVICE.leaving() {
            return;
        }
        match ended {
            // It ended so that this version's own takes over.
            Ok(Ended::Kept) => continue,
            Ok(Ended::Unasked) => {}
            Err(error) => {
                tracing::warn!(%error, "the daemon's supervisor could not be started");
            }
        }
        ended_soon = if started.elapsed() < SOON {
            ended_soon + 1
        } else {
            1
        };
        if ended_soon == SUPERVISOR_LIMIT {
            SERVICE.end();
            duties.line.stay_alone();
            tracing::warn!(
                "{SUPERVISOR_LIMIT} supervisors in a row ended; if this daemon ends unasked, it won't come back by itself"
            );
            // Nobody is left to go back, or to say that the trial is over.
            while duties.line.is_proving() || (duties.line.stays() && served.elapsed() < trial()) {
                if SERVICE.leaving() {
                    return;
                }
                thread::sleep(PROVING);
            }
            if duties.line.stays() {
                duties.line.kept();
            }
            if duties.line.select() {
                (duties.kept)();
            }
            return;
        }
        tracing::warn!("the daemon's supervisor ended; starting another");
        thread::sleep(PAUSES[ended_soon as usize]);
        if SERVICE.leaving() {
            return;
        }
    }
}

/// Why a supervisor ended.
enum Ended {
    /// The daemon has passed its trial.
    Kept,
    Unasked,
}

/// Returns once the supervisor has ended.
fn stay_supervised(duties: &Duties, kept: &Kept, channel: Option<Channel>) -> io::Result<Ended> {
    let (channel, child) = match channel {
        Some(channel) => (channel, None),
        None => {
            let (channel, child) = Channel::supervisor()?;
            (channel, Some(child))
        }
    };
    let word = Word {
        serving: Some(duties.line.serving(&duties.arguments)),
        ..Word::default()
    };
    let mut ended = Ended::Unasked;
    let told = channel.hand_over(word, kept);
    if told.is_ok() {
        // Only now can the word that the daemon is leaving follow.
        SERVICE.begin(channel.0.as_fd())?;
        duties.line.begin(&channel)?;
        // That can take a while, so it waits until somebody would start this
        // daemon again. It still comes before the next version's turn.
        if duties.line.select() {
            (duties.kept)();
        }
        while let Ok((word, _)) = channel.receive() {
            if word.let_go {
                part(duties, kept, &channel);
            }
            if let Some(reason) = word.refused {
                duties.line.answer(reason);
            }
            if word.put_off {
                duties.line.put_off();
            }
            if word.kept {
                ended = Ended::Kept;
                duties.line.kept();
            }
        }
    }
    drop(channel);
    if let Some(mut child) = child {
        child.wait()?;
    }
    told.map(|()| ended)
}

/// Lets go for the daemon that takes this one's place, and ends. Nothing is
/// taken apart on the way: whatever is still held is freed by the exit, as
/// after a crash. Returns if this daemon goes on, or stops instead.
fn part(duties: &Duties, kept: &Kept, channel: &Channel) {
    let (note, fence) = match (duties.part)() {
        LetGo::Done(note, fence) => (note, fence),
        LetGo::Cant(why) => {
            tracing::warn!(%why, "this daemon can't let go now, so it goes on");
            // A supervisor that can't hear it has ended. The next one hears
            // which program is still wanted.
            let _ = channel.say(&Word {
                cant: Some(why),
                ..Word::default()
            });
            return;
        }
        LetGo::Stopping => return,
    };
    let gone = channel.pass_on(
        Word {
            gone: Some(note),
            fence: Some(fence),
            ..Word::default()
        },
        None,
    );
    if let Err(error) = gone {
        tracing::warn!(%error, "the daemon's supervisor ended before another daemon had its place; starting this one again");
        if let Err(error) = start_again(duties, kept) {
            tracing::error!(%error, "nobody starts this daemon again until a client does");
        }
    }
    // SAFETY: _exit only ends this process. The handlers and destructors it
    // passes over would free the lease and remove the socket, which the next
    // daemon goes on with.
    unsafe { libc::_exit(0) }
}

/// Has another supervisor start this program again once this process has ended.
fn start_again(duties: &Duties, kept: &Kept) -> io::Result<()> {
    let (channel, mut supervisor) = Channel::supervisor()?;
    let result = channel.restart(duties.line.serving(&duties.arguments), kept);
    // A child that didn't answer in time must never start later with a
    // listener left in its inbox. It cannot have started a daemon yet:
    // this process still holds its end of the channel and hasn't exited.
    if result.is_err() && supervisor.kill().is_ok() {
        let _ = supervisor.wait();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_that_ran_for_a_while_is_started_again_at_once() {
        let mut deaths = Deaths::default();
        for _ in 0..10 {
            assert_eq!(deaths.after(SOON, true), Some(Duration::ZERO));
        }
    }

    #[test]
    fn a_daemon_that_keeps_ending_waits_longer_each_time_but_always_comes_back() {
        let mut deaths = Deaths::default();
        let pauses: Vec<_> = (0..8)
            .map(|_| deaths.after(Duration::from_secs(5), true).unwrap())
            .collect();
        assert_eq!(pauses[..PAUSES.len()], PAUSES);
        assert_eq!(pauses[PAUSES.len()..], [PAUSES[PAUSES.len() - 1]; 2]);
        assert_eq!(deaths.after(SOON, true), Some(Duration::ZERO));
    }

    #[test]
    fn daemons_that_never_serve_are_given_up_on() {
        let mut deaths = Deaths::default();
        assert!(deaths.after(SOON, true).is_some());
        assert!(deaths.after(Duration::ZERO, false).is_some());
        assert!(deaths.after(Duration::ZERO, false).is_some());
        assert_eq!(deaths.after(Duration::ZERO, false), None);
    }

    /// It answers clients while it still opens what is saved, so that it serves
    /// doesn't mean that it can start.
    #[test]
    fn a_daemon_counts_as_started_only_once_its_start_is_finished() {
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        let daemon = Channel(daemon);
        let mut service = Service {
            channel: Some(Channel(supervisor)),
            process: None,
            child: None,
            silent_from: None,
            started: Instant::now(),
            served: None,
            has_started: false,
            has_selected: false,
            stands_by: false,
        };
        let line = Line::default();
        let serving = Word {
            serving: Some(line.serving(&[])),
            ..Word::default()
        };
        daemon.say(&serving).unwrap();
        line.begin(&daemon).unwrap();
        assert!(matches!(
            hear(&mut [&mut service], None).unwrap(),
            Some((0, Heard::Said(word, _))) if word.serving.is_some()
        ));
        assert!(!service.has_started);

        line.started();
        hear(&mut [&mut service], None).unwrap();
        assert!(service.has_started);
        // The next supervisor hears it at once.
        assert!(heard_first(&line).unwrap().started);
    }

    #[test]
    fn a_later_word_is_read_without_what_is_new_in_it() {
        let word: Word =
            serde_json::from_str(r#"{"serving":{"arguments":["--a"],"new":1},"other":{}}"#)
                .unwrap();
        assert_eq!(word.serving.unwrap().arguments, ["--a"]);
        assert!(!word.leaving);
    }

    /// The supervisor has ended, and `last` is what the daemon before says
    /// before it ends too.
    fn after_the_supervisor(last: Option<Word>) -> io::Result<Word> {
        let (before, supervisor) = UnixStream::pair().unwrap();
        let before = Channel(before);
        if let Some(last) = last {
            before.say(&last).unwrap();
        }
        drop(before);
        let go = Go {
            trial: Some(Before {
                program: "before".into(),
                ..Before::default()
            }),
            ..Go::default()
        };
        go.alone(&mut Service::letting_go(Some(supervisor.into()), None)?)
    }

    #[test]
    fn a_daemon_that_stands_by_hears_the_one_before_it() {
        let note = Note {
            windows: vec![7],
            ..Note::default()
        };
        let gone = Word {
            gone: Some(note.clone()),
            ..Word::default()
        };
        // The supervisor may have heard it already.
        for (last, replaces) in [(Some(gone), Some(note)), (None, None)] {
            let go = after_the_supervisor(last).unwrap().go.unwrap();
            assert_eq!(go.replaces, replaces);
            assert_eq!(go.trial.unwrap().program, Path::new("before"));
        }
    }

    #[test]
    fn a_daemon_that_stands_by_sees_whether_the_one_before_it_ended_first() {
        let (line, _far) = UnixStream::pair().unwrap();
        let (own, supervisor) = UnixStream::pair().unwrap();
        let mut child = std::process::Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let before = Service::letting_go(Some(line.into()), Some(child.id())).unwrap();
        let own = Channel(own);
        Channel(supervisor).say(&Word::default()).unwrap();
        assert!(!before.ends_before_word_from(&own));
        own.receive().unwrap();

        let (own, _supervisor) = UnixStream::pair().unwrap();
        drop(child.stdin.take());
        assert!(before.ends_before_word_from(&Channel(own)));
        child.wait().unwrap();
    }

    #[test]
    fn the_wait_for_the_program_ends_when_it_is_read_or_time_is_up() {
        let far = Instant::now() + Duration::from_secs(60);
        let mut left = [9, 4, 0, 7].into_iter();
        assert_eq!(until_read(far, || left.next()), Some(0));
        assert_eq!(left.next(), Some(7), "nobody asked again");

        assert_eq!(until_read(far, || None), None);
        assert_eq!(until_read(Instant::now(), || Some(5)), Some(5));
        let limit = Instant::now() + Duration::from_millis(30);
        assert_eq!(until_read(limit, || Some(5)), Some(5));
        assert!(Instant::now() >= limit);
        // The one before gives up on it only after both.
        assert!(READ_BY < WARMING);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_that_left_memory_is_read_to_its_end() {
        // On a disk, and longer than one request reads anywhere we know of.
        let mut file = tempfile::tempfile_in("/var/tmp").unwrap();
        io::Write::write_all(&mut file, &vec![7; 12 << 20]).unwrap();
        file.sync_all().unwrap();
        // SAFETY: posix_fadvise takes scalar arguments and a live descriptor.
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        let mut program = OwnProgram::map(file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let left = until_read(deadline, || {
            let missing = program.missing()?;
            program.ask(deadline);
            Some(missing)
        });
        assert_eq!(left, Some(0));
        assert!(OwnProgram::map(tempfile::tempfile().unwrap()).is_none());
        assert!(OwnProgram::open().unwrap().missing().is_some());
    }

    #[test]
    fn a_daemon_that_stands_by_leaves_the_place_to_one_that_goes_on_or_stops() {
        let stays = Word {
            cant: Some("it still starts".into()),
            ..Word::default()
        };
        let stops = Word {
            leaving: true,
            ..Word::default()
        };
        for (last, why) in [(stays, "it still starts"), (stops, "told to stop")] {
            let error = after_the_supervisor(Some(last)).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }

    /// What the next supervisor hears first, if anything.
    fn heard_first(line: &Line) -> Option<Word> {
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        Channel(supervisor).receive().ok().map(|(word, _)| word)
    }

    /// What a daemon hears that takes the place of `/versions/one`.
    fn on_trial() -> Go {
        Go {
            trial: Some(Before {
                program: "/versions/one/bin/cagentsd".into(),
                arguments: vec!["--a".into()],
                ..Before::default()
            }),
            ..Go::default()
        }
    }

    #[test]
    fn whoever_serves_sees_to_it_that_a_version_that_stays_is_selected() {
        let line = Line::default();
        assert!(!line.select());
        line.follow(&on_trial());
        line.healthy();
        line.kept();
        assert!(line.serving(&[]).unselected);
        assert!(line.select());
        assert!(!line.select());

        // That one ended before it had worked.
        let next = Line::default();
        next.follow(&Go {
            unselected: true,
            ..Go::default()
        });
        assert!(heard_first(&next).is_none());
        assert!(next.select());
        next.selected();
        assert!(heard_first(&next).unwrap().selected);
        assert!(!next.serving(&[]).unselected);
        assert!(!next.select());
    }

    #[test]
    fn a_supervisor_that_comes_later_goes_on_with_the_trial() {
        let line = Line::default();
        line.follow(&on_trial());
        assert_eq!(line.serving(&[]).trial, on_trial().trial);
        assert!(heard_first(&line).is_none());
        line.healthy();
        assert!(heard_first(&line).unwrap().healthy);
        assert!(heard_first(&line).unwrap().healthy);
        assert!(line.stays());
        line.kept();
        assert!(heard_first(&line).is_none());
        assert_eq!(line.serving(&[]).trial, None);

        assert!(!line.unwell("it is on trial no more".into()));

        line.follow(&on_trial());
        assert!(line.unwell("a window is missing".into()));
        // What is found later doesn't mend it.
        line.healthy();
        assert_eq!(
            heard_first(&line).unwrap().unwell,
            Some("a window is missing".into())
        );
        assert!(!line.stays());
    }

    #[test]
    fn a_version_on_trial_is_replaced_once_it_is_healthy() {
        let line = Line::default();
        let program = |version| PathBuf::from(format!("/versions/{version}/bin/cagentsd"));
        assert_eq!(
            line.replace(program("three")),
            Err(CantReplace::Unsupervised)
        );
        line.follow(&on_trial());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        // The last one asked for counts.
        assert_eq!(line.replace(program("three")), Ok(()));
        assert_eq!(line.replace(program("four")), Ok(()));
        assert_eq!(line.wanted(), Some(program("four")));

        line.healthy();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.healthy);
        let asked = supervisor.receive().unwrap().0.replace.unwrap();
        assert_eq!(asked.program, program("four"));
        // Asked for twice, it still comes once.
        assert_eq!(line.replace(program("four")), Ok(()));
        assert_eq!(line.replace(program("three")), Err(CantReplace::Underway));

        line.answer("it doesn't start".into());
        assert_eq!(line.wanted(), None);
        assert_eq!(line.unfit().unwrap().reason, "it doesn't start");
        assert_eq!(line.replace(program("three")), Ok(()));
        let asked = supervisor.receive().unwrap().0.replace.unwrap();
        assert_eq!(asked.program, program("three"));
    }

    #[test]
    fn going_back_to_the_version_before_during_a_trial_does_not_wait_for_healthy() {
        let line = Line::default();
        line.follow(&on_trial());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        let before = PathBuf::from("/versions/one/bin/cagentsd");
        let forward = PathBuf::from("/versions/three/bin/cagentsd");

        // A queued forward update before healthy is cleared once going back
        // begins, so healthy() cannot clobber the underway return, and a later
        // forward request while going back is underway is refused.
        assert_eq!(line.replace(forward.clone()), Ok(()));
        assert_eq!(line.replace(before.clone()), Ok(()));
        assert_eq!(line.replace(forward), Err(CantReplace::Underway));
        assert_eq!(line.replace(before.clone()), Ok(()));
        line.healthy();

        let supervisor = Channel(supervisor);
        let asked = supervisor.receive().unwrap().0.replace.unwrap();
        assert_eq!(asked.program, before);
        assert!(supervisor.receive().unwrap().0.healthy);
        assert_eq!(line.wanted(), Some(before));
    }

    #[test]
    fn trial_health_and_silence_are_preserved_while_returning_to_before() {
        let directory = tempfile::tempdir().unwrap();
        let mut place = Place {
            kept: kept_in(directory.path()),
            program: None,
            arguments: Vec::new(),
            back: None,
            instead: None,
            unselected: false,
        };
        let service_on = |channel: UnixStream| Service {
            channel: Some(Channel(channel)),
            process: None,
            child: None,
            silent_from: None,
            started: Instant::now(),
            served: Some(Instant::now()),
            has_started: false,
            has_selected: false,
            stands_by: false,
        };

        // Trial daemon says healthy while `before` fails to warm up.
        let (trial_tx, trial_rx) = UnixStream::pair().unwrap();
        let (before_tx, before_rx) = UnixStream::pair().unwrap();
        let (mut trial, mut before) = (service_on(trial_rx), service_on(before_rx));
        let mut health = TrialHealth::default();
        Channel(trial_tx)
            .say(&Word {
                healthy: true,
                ..Word::default()
            })
            .unwrap();
        Channel(before_tx)
            .say(&Word {
                cant: Some("busy".into()),
                ..Word::default()
            })
            .unwrap();
        assert!(matches!(
            trial.await_ready(&mut before, &mut place, Some(&mut health)).unwrap(),
            Warmed::Refused(why) if why == "busy"
        ));
        assert!(health.healthy);
        assert_eq!(health.unwell, None);

        // Trial daemon says unwell while parting is put off.
        let (trial_tx, trial_rx) = UnixStream::pair().unwrap();
        let mut trial = service_on(trial_rx);
        let mut health = TrialHealth::default();
        let trial_tx = Channel(trial_tx);
        trial_tx
            .say(&Word {
                unwell: Some("a window is missing".into()),
                ..Word::default()
            })
            .unwrap();
        trial_tx
            .say(&Word {
                cant: Some("an update is running".into()),
                ..Word::default()
            })
            .unwrap();
        assert!(matches!(
            trial.parted(Some(&mut health)).unwrap(),
            Parted::Stays(why) if why == "an update is running"
        ));
        assert_eq!(health.unwell, Some("a window is missing".into()));

        // A trial daemon that goes silent during warm-up is reported as Silent,
        // not Settled (word.leaving).
        let (before_tx, before_rx) = UnixStream::pair().unwrap();
        let _keep_before_open = before_tx;
        let (_trial_tx, trial_rx) = UnixStream::pair().unwrap();
        let mut trial = service_on(trial_rx);
        trial.channel = None;
        trial.process = Some(PinnedProcess::open(std::process::id()).unwrap());
        trial.silent_from = Some(Instant::now());
        let mut before = service_on(before_rx);
        let mut health = TrialHealth::default();
        assert!(matches!(
            trial
                .await_ready(&mut before, &mut place, Some(&mut health))
                .unwrap(),
            Warmed::Silent
        ));
    }

    #[test]
    fn a_version_asked_for_between_two_supervisors_is_told_to_the_next() {
        let line = Line::default();
        line.follow(&Go::default());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        drop(supervisor);
        assert!(line.is_kept());
        let program = PathBuf::from("/versions/two/bin/cagentsd");
        assert_eq!(line.replace(program.clone()), Ok(()));
        let asked = heard_first(&line).unwrap().replace.unwrap();
        assert_eq!(asked.program, program);
    }

    /// Whoever asks again at each change would never end if a refusal were one.
    #[test]
    fn whoever_goes_by_the_line_hears_of_each_change_and_of_no_refusal() {
        let line = Line::default();
        line.follow(&Go::default());
        let (heard, changes) = mpsc::channel();
        line.tell(move || heard.send(()).unwrap());
        let news = || changes.try_iter().count();
        let program = |version| PathBuf::from(format!("/versions/{version}/bin/cagentsd"));
        assert_eq!(line.replace(program("two")), Ok(()));
        assert_eq!(news(), 1);
        assert_eq!(line.replace(program("two")), Ok(()));
        assert_eq!(line.replace(program("three")), Err(CantReplace::Underway));
        assert_eq!(news(), 0);
        line.answer("it doesn't start".into());
        assert_eq!(news(), 1);
        assert_eq!(line.replace(program("two")), Ok(()));
        line.put_off();
        assert_eq!(news(), 2);
        line.follow(&on_trial());
        line.healthy();
        assert_eq!(news(), 2);
        line.kept();
        line.stay_alone();
        assert_eq!(news(), 2);
        assert!(!line.is_kept());
        assert_eq!(line.replace(program("two")), Err(CantReplace::Unsupervised));
        assert_eq!(news(), 0);
    }

    #[test]
    fn a_version_that_does_not_do_is_not_replaced_by_the_next_one() {
        let line = Line::default();
        line.follow(&on_trial());
        assert_eq!(line.replace("/versions/three/bin/cagentsd".into()), Ok(()));
        line.unwell("a window is missing".into());
        line.healthy();
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.unwell.is_some());
        assert!(supervisor.receive().is_err());
    }

    /// A daemon that came back because another version waited in vain for
    /// something that ran.
    fn back(again: bool) -> Line {
        let line = Line::default();
        line.follow(&Go {
            back: Some(Back {
                unfit: Unfit {
                    program: "/versions/two/bin/cagentsd".into(),
                    reason: "a running chat or terminal couldn't carry over".into(),
                },
                missing: Note {
                    sessions: vec![uuid::Uuid::nil()],
                    ..Note::default()
                },
                again,
            }),
            ..Go::default()
        });
        line
    }

    #[test]
    fn a_waiting_client_ends_a_long_pause() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("socket");
        let kept = kept_in(directory.path());
        let short = Duration::from_millis(30);
        let started = Instant::now();
        kept.await_client(short).unwrap();
        assert!(started.elapsed() >= short);

        let _client = UnixStream::connect(&path).unwrap();
        let started = Instant::now();
        kept.await_client(SOON).unwrap();
        assert!(started.elapsed() < SOON / 2);
    }

    #[test]
    fn a_person_is_told_from_the_third_early_end_until_one_lives_on() {
        let after = |deaths| {
            let line = Line::default();
            line.follow(&Go {
                deaths,
                ..Go::default()
            });
            line
        };
        assert_eq!(after(0).trouble(), None);
        assert_eq!(after(TOLD_FROM - 1).trouble(), None);

        let line = after(TOLD_FROM);
        assert_eq!(
            line.trouble().unwrap(),
            "It ended unexpectedly 3 times in a row and was started again each time"
        );
        line.lock().deaths.as_mut().unwrap().until = Instant::now();
        assert_eq!(line.trouble(), None);
    }

    #[test]
    fn a_version_is_at_fault_if_what_it_missed_goes_on_without_it() {
        let line = back(false);
        assert_eq!(line.unfit(), None);
        assert!(line.wanted().is_some());
        assert_eq!(
            line.replace("/versions/three/bin/cagentsd".into()),
            Err(CantReplace::Underway)
        );
        line.blame();
        assert_eq!(line.wanted(), None);
        assert_eq!(
            line.unfit().unwrap().reason,
            "a running chat or terminal couldn't carry over"
        );
    }

    #[test]
    fn a_version_that_was_not_at_fault_is_tried_once_more() {
        let line = back(false);
        line.excuse();
        assert_eq!(line.unfit(), None);
        let replace = heard_first(&line).unwrap().replace.unwrap();
        assert_eq!(
            replace,
            Replace {
                program: "/versions/two/bin/cagentsd".into(),
                again: true,
            }
        );

        // If that retry is put off (e.g. an installer held the fence), asking
        // for the same version again still carries `again: true` so it cannot
        // loop indefinitely.
        line.put_off();
        assert_eq!(line.wanted(), None);
        assert_eq!(line.replace("/versions/two/bin/cagentsd".into()), Ok(()));
        let retried = heard_first(&line).unwrap().replace.unwrap();
        assert_eq!(
            retried,
            Replace {
                program: "/versions/two/bin/cagentsd".into(),
                again: true,
            }
        );

        let line = back(true);
        assert_eq!(line.wanted(), None);
        assert!(line.unfit().is_some());
    }

    #[test]
    fn a_daemon_on_its_own_says_that_no_other_takes_its_place() {
        let program = PathBuf::from("/versions/three/bin/cagentsd");
        let alone = Unfit {
            program: program.clone(),
            reason: ALONE.into(),
        };
        let line = Line::default();
        line.follow(&on_trial());
        assert_eq!(line.replace(program.clone()), Ok(()));
        line.stay_alone();
        assert_eq!((line.wanted(), line.unfit()), (None, Some(alone)));
        assert_eq!(line.replace(program), Err(CantReplace::Unsupervised));
        // It still finds out by itself whether it stays.
        assert!(line.is_proving());
        assert!(!line.stays());
        line.healthy();
        assert!(!line.is_proving());
        assert!(line.stays());

        let line = back(false);
        line.stay_alone();
        line.excuse();
        assert_eq!(line.wanted(), None);
        assert_eq!(line.unfit().unwrap().reason, ALONE);
    }

    #[test]
    fn a_version_that_goes_on_with_a_fault_says_so_until_it_is_selected() {
        let instead = Some(Instead {
            reason: "a window didn't connect again".into(),
            for_good: true,
        });
        let line = Line::default();
        line.follow(&Go {
            instead: instead.clone(),
            ..Go::default()
        });
        assert_eq!(
            line.trouble().unwrap(),
            "This version goes on although a window didn't connect again, \
             because the one from before doesn't start any more"
        );
        assert_eq!(line.serving(&[]).instead, instead);
        // Once it is selected, it is a version like any other.
        assert!(line.stays());
        line.kept();
        assert_eq!(line.serving(&[]).instead, None);
        assert_eq!(line.trouble(), None);
    }

    #[test]
    fn keep_now_ends_trial_as_soon_as_the_service_is_healthy() {
        let line = Line::default();
        line.follow(&on_trial());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        // Before healthy, keep_now waits for healthy rather than sending early.
        line.keep_now();
        let supervisor = Channel(supervisor);
        line.healthy();
        assert!(supervisor.receive().unwrap().0.healthy);
        assert!(supervisor.receive().unwrap().0.keep_now);

        // A new supervisor that takes over hears keep_now too.
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.healthy);
        assert!(supervisor.receive().unwrap().0.keep_now);

        // Once kept, keep_now is cleared.
        line.kept();
        assert!(heard_first(&line).is_none());
    }

    #[test]
    fn keep_now_and_replace_back_never_promote_rejected_version() {
        let before = PathBuf::from("/versions/one/bin/cagentsd");

        // Order 1a: keep_now before replace while still proving.
        let line = Line::default();
        line.follow(&on_trial());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.keep_now();
        assert!(line.keep_requested());
        assert_eq!(line.replace(before.clone()), Ok(()));
        assert!(!line.keep_requested());
        line.healthy();
        let supervisor = Channel(supervisor);
        let first = supervisor.receive().unwrap().0;
        assert!(!first.keep_now);
        assert_eq!(first.replace.unwrap().program, before);
        let next = supervisor.receive().unwrap().0;
        assert!(next.healthy);
        assert!(!next.keep_now);
        // Reconnecting a supervisor must not replay keep_now either.
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.healthy);
        let replayed = supervisor.receive().unwrap().0;
        assert!(!replayed.keep_now);
        assert_eq!(replayed.replace.unwrap().program, before);
        assert!(supervisor.receive().is_err());

        // Order 1b: keep_now after healthy, then replace(before) clears it.
        let line = Line::default();
        line.follow(&on_trial());
        line.healthy();
        line.keep_now();
        assert!(line.keep_requested());
        assert_eq!(line.replace(before.clone()), Ok(()));
        assert!(!line.keep_requested());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        line.end();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.healthy);
        let replayed = supervisor.receive().unwrap().0;
        assert!(!replayed.keep_now);
        assert_eq!(replayed.replace.unwrap().program, before);
        assert!(supervisor.receive().is_err());

        // Order 2a: replace(before) before keep_now while still proving.
        let line = Line::default();
        line.follow(&on_trial());
        assert_eq!(line.replace(before.clone()), Ok(()));
        line.keep_now();
        assert!(!line.keep_requested());

        // Order 2b: replace(before) before keep_now while healthy.
        let line = Line::default();
        line.follow(&on_trial());
        line.healthy();
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        line.begin(&Channel(daemon)).unwrap();
        let supervisor = Channel(supervisor);
        assert!(supervisor.receive().unwrap().0.healthy);
        assert_eq!(line.replace(before.clone()), Ok(()));
        assert_eq!(
            supervisor.receive().unwrap().0.replace.unwrap().program,
            before
        );
        line.keep_now();
        assert!(!line.keep_requested());
        line.end();
        assert!(supervisor.receive().is_err());

        // Unwell trial ignores keep_now too.
        let line = Line::default();
        line.follow(&on_trial());
        line.unwell("a window crashed".into());
        line.keep_now();
        assert!(!line.keep_requested());
    }

    #[test]
    fn the_word_a_signal_handler_sends_is_the_one_the_supervisor_reads() {
        let word = Word {
            leaving: true,
            ..Word::default()
        };
        let frame = serde_json::to_vec(&word).unwrap();
        assert_eq!(daemon::supervision::LEAVING[4..], frame);
    }

    #[test]
    fn how_hides_raw_exit_and_signal_details_except_newer_store() {
        use std::os::unix::process::ExitStatusExt;

        let exit_one = ExitStatus::from_raw(1 << 8);
        let segv = ExitStatus::from_raw(11);
        let newer = ExitStatus::from_raw(i32::from(daemon::NEWER_STORE_EXIT) << 8);

        assert_eq!(how(None), " unexpectedly");
        assert_eq!(how(Some(exit_one)), " unexpectedly");
        assert_eq!(how(Some(segv)), " unexpectedly");
        assert_eq!(how(Some(newer)), format!(": {NEEDS_NEWER}"));

        assert_eq!(ended_before_ready(None), "it ended before it was ready");
        assert_eq!(
            ended_before_ready(Some(exit_one)),
            "it ended before it was ready"
        );
        assert_eq!(
            ended_before_ready(Some(segv)),
            "it ended before it was ready"
        );
        assert_eq!(
            ended_before_ready(Some(newer)),
            format!("it ended before it was ready: {NEEDS_NEWER}")
        );
    }

    fn kept_in(directory: &Path) -> Kept {
        Kept {
            listener: UnixListener::bind(directory.join("socket")).unwrap(),
            lock: File::create(directory.join("lock")).unwrap(),
        }
    }

    #[test]
    fn a_replacement_supervisor_receives_the_listener_before_the_daemon_exits() {
        let directory = tempfile::tempdir().unwrap();
        let kept = kept_in(directory.path());
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        let sender = thread::spawn(move || Channel(daemon).restart(Serving::default(), &kept));
        let (_service, _, received) = Service::parent(Channel(supervisor)).unwrap();
        sender.join().unwrap().unwrap();

        assert!(received.is_current(&directory.path().join("lock")).unwrap());
        let _client = UnixStream::connect(directory.path().join("socket")).unwrap();
        received.listener.set_nonblocking(true).unwrap();
        let _connection = received.listener.accept().unwrap();
    }

    #[test]
    fn a_restart_needs_the_supervisors_receipt() {
        for reply in [None, Some(Word::default())] {
            let directory = tempfile::tempdir().unwrap();
            let kept = kept_in(directory.path());
            let (daemon, supervisor) = UnixStream::pair().unwrap();
            let sender = thread::spawn(move || Channel(daemon).restart(Serving::default(), &kept));
            let supervisor = Channel(supervisor);
            let (word, received) = supervisor.receive().unwrap();
            assert!(word.restart && received.is_some());
            if let Some(reply) = reply {
                supervisor.say(&reply).unwrap();
            }
            drop(supervisor);
            assert!(sender.join().unwrap().is_err());
        }
    }

    #[test]
    fn a_supervisor_never_confirms_a_restart_without_the_listener() {
        let (daemon, supervisor) = UnixStream::pair().unwrap();
        let daemon = Channel(daemon);
        daemon
            .say(&Word {
                serving: Some(Serving::default()),
                restart: true,
                ..Word::default()
            })
            .unwrap();
        assert!(Service::parent(Channel(supervisor)).is_err());
        assert!(daemon.receive().is_err());
    }

    #[test]
    fn inherited_channel_accepts_a_peer_that_already_closed() {
        let directory = tempfile::tempdir().unwrap();
        let kept = kept_in(directory.path());
        let (ours, theirs) = UnixStream::pair().unwrap();
        // Ordinary supervision, including older peers, needs no receipt.
        let word = Word {
            serving: Some(Serving::default()),
            ..Word::default()
        };
        Channel(theirs).hand_over(word, &kept).unwrap();
        Channel::verify_connected(&ours).unwrap();
        let (service, _, _) = Service::parent(Channel(ours)).unwrap();
        assert!(service.channel.is_some());

        let listener = UnixListener::bind(directory.path().join("unconnected.sock")).unwrap();
        let as_stream = UnixStream::from(OwnedFd::from(listener));
        assert!(Channel::verify_connected(&as_stream).is_err());

        let file = File::open("/dev/null").unwrap();
        let as_stream = UnixStream::from(OwnedFd::from(file));
        assert!(Channel::verify_connected(&as_stream).is_err());
    }
}
