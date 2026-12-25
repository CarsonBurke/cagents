//! A small process that starts the daemon again when it ends unasked.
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
//! The two watch each other. A daemon whose supervisor ended starts another.
//!
//! They talk over the socket that is the started one's standard input, in
//! frames of one JSON object each. A reader passes over fields it doesn't know,
//! as the supervisor can be older than the daemon it serves.

use crate::{
    daemon::{
        self, HostLease, RuntimePaths,
        supervision::{SERVICE, SUPERVISOR_ENV},
    },
    descriptor_frame::{FrameByteOrder, receive_json_with_fds_until, send_json_with_fds_until},
    pinned_process::{PinnedProcess, peer_credentials},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, OsStr},
    fs::{self, File},
    io,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{
            fs::MetadataExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, ExitCode, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// A daemon on macOS can't be started again from its own image yet.
const AVAILABLE: bool = cfg!(target_os = "linux");

const SUPERVISE: &str = "--supervise";
/// Starts a daemon that goes on where one that ended left off.
pub const SUPERVISED: &str = "--supervised";

const DAEMON_NAME: &CStr = c"cagentsd";
/// Tools find the daemon by its process name, so this has another one.
const SUPERVISOR_NAME: &CStr = c"cagents-keeper";

const FRAME_LIMIT: usize = 64 * 1024;
const DESCRIPTOR_LIMIT: usize = 8;
/// For a frame whose first byte is there.
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
/// A process closes its descriptors a little before it is seen to have ended.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a daemon that is leaving waits for its supervisor to have ended.
const LETTING_GO: Duration = Duration::from_secs(2);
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
/// After this many daemons in a row that ended before they served, the
/// supervisor lets go. Whoever starts the next one is told why it fails.
const UNSERVED_LIMIT: u32 = 3;
/// After this many supervisors in a row that ended soon, a daemon goes on
/// without one. The pauses between them are shorter than [`LETTING_GO`].
const SUPERVISOR_LIMIT: u32 = 3;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Word {
    /// The daemon serves. The first one brings what the next daemon needs, as
    /// does a later one when that has changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    serving: Option<Serving>,
    /// The daemon stops because it should: [`daemon::supervision::LEAVING`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    leaving: bool,
    /// The daemon before this one has ended. Its place is this one's.
    #[serde(skip_serializing_if = "Option::is_none")]
    go: Option<Go>,
    /// What each descriptor that came along is, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    descriptors: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Serving {
    /// The daemon's own arguments, for the next one.
    arguments: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Go {
    /// How many daemons in a row have ended soon after their start.
    deaths: u32,
    /// How the last one ended, where the supervisor could see it.
    ended: Option<String>,
}

/// What one daemon leaves the next.
struct Kept {
    listener: UnixListener,
    lock: File,
}

impl Kept {
    const LISTENER: &str = "listener";
    const LOCK: &str = "lock";

    fn from_descriptors(names: &[String], descriptors: Vec<OwnedFd>) -> io::Result<Option<Self>> {
        if names.len() != descriptors.len() {
            return Err(invalid("descriptors came without their names"));
        }
        let (mut listener, mut lock) = (None, None);
        for (name, descriptor) in names.iter().zip(descriptors) {
            match name.as_str() {
                Self::LISTENER => listener = Some(UnixListener::from(descriptor)),
                Self::LOCK => lock = Some(File::from(descriptor)),
                _ => {}
            }
        }
        match (listener, lock) {
            (Some(listener), Some(lock)) => Ok(Some(Self { listener, lock })),
            (None, None) => Ok(None),
            _ => Err(invalid("the listener and the lease come together")),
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

/// Whether this thread's process is told to stop when its parent ends.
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
    /// Takes the channel this process was started with, and leaves nothing on
    /// standard input.
    fn from_stdin() -> io::Result<Self> {
        let channel = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
        channel.peer_addr()?;
        let null = File::open("/dev/null")?;
        // SAFETY: standard input is this process's own, and the copy above is
        // the one that is used.
        if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(channel))
    }

    /// Starts a copy of this process in another role, on a new channel.
    fn start(name: &OsStr, arguments: &[String], ends: Ends) -> io::Result<(Self, Child)> {
        let (ours, theirs) = UnixStream::pair()?;
        let image = crate::process::own_image()?;
        let mut command = crate::descriptor_limit::companion(image.path());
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

    fn send(&self, word: Word, kept: &Kept) -> io::Result<()> {
        let word = Word {
            descriptors: vec![Kept::LISTENER.into(), Kept::LOCK.into()],
            ..word
        };
        send_json_with_fds_until(
            &self.0,
            &word,
            &[kept.listener.as_fd(), kept.lock.as_fd()],
            Instant::now() + FRAME_TIMEOUT,
            FRAME_LIMIT,
            DESCRIPTOR_LIMIT,
            FrameByteOrder::LittleEndian,
        )
        .map_err(io::Error::other)
    }

    /// Waits for the next word as long as it takes.
    ///
    /// # Errors
    ///
    /// The other end was closed, or can't be understood.
    fn receive(&self) -> io::Result<(Word, Option<Kept>)> {
        crate::descriptor::wait_for_activity(self.0.as_fd(), libc::POLLIN, None)?;
        let (word, descriptors) = receive_json_with_fds_until::<Word>(
            &self.0,
            Instant::now() + FRAME_TIMEOUT,
            FRAME_LIMIT,
            DESCRIPTOR_LIMIT,
            FrameByteOrder::LittleEndian,
        )
        .map_err(io::Error::other)?;
        let kept = Kept::from_descriptors(&word.descriptors, descriptors)?;
        Ok((word, kept))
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
    let (word, kept) = channel.receive()?;
    let (Some(Serving { mut arguments }), Some(mut kept)) = (word.serving, kept) else {
        return Err(invalid("the daemon didn't say what it serves with"));
    };
    let mut deaths = Deaths::default();
    let mut service = Service::parent(channel)?;
    loop {
        let ended = service.watch(&mut kept, &mut arguments)?;
        let status = match ended {
            Ended::Leaving | Ended::Unheard => return Ok(()),
            Ended::Died(status) => status,
        };
        if status.and_then(|status| status.code()) == Some(daemon::NEWER_STORE_EXIT.into()) {
            // Starting it again wouldn't help. Whoever starts the next one is
            // told that it takes a newer version.
            return Err(io::Error::other(
                "only a newer version can use what is saved here",
            ));
        }
        let mut lived = service.started.elapsed();
        let mut served = service.served;
        service = loop {
            let Some(pause) = deaths.after(lived, served) else {
                return Err(io::Error::other(format!(
                    "{UNSERVED_LIMIT} daemons in a row ended before they served"
                )));
            };
            // The last daemon may have ended while it wrote its record. Then
            // this process can only be stopped by its own number.
            if let Err(error) = daemon::stand_in_for_daemon(&kept.lock) {
                eprintln!("cagentsd supervisor: stand in for the daemon: {error}");
            }
            thread::sleep(pause);
            if !kept.is_current(&lock)? {
                return Ok(());
            }
            let go = Go {
                deaths: deaths.soon,
                ended: status.map(|status| status.to_string()),
            };
            match Service::start(&arguments, &kept, go) {
                Ok(service) => break service,
                Err(error) => eprintln!("cagentsd supervisor: start the daemon again: {error}"),
            }
            (lived, served) = (Duration::ZERO, false);
        };
    }
}

/// What the daemons that ended say about starting another.
#[derive(Default)]
struct Deaths {
    /// In a row, each soon after its start.
    soon: u32,
    /// In a row, each before it served.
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
    started: Instant,
    served: bool,
}

enum Ended {
    Leaving,
    Died(Option<ExitStatus>),
    /// It runs on without being heard, so it starts another supervisor.
    Unheard,
}

impl Service {
    fn parent(channel: Channel) -> io::Result<Self> {
        let pid = peer_credentials(&channel.0)?.pid;
        let process = match PinnedProcess::socket_peer(&channel.0, pid) {
            Ok(process) => Some(process),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    // Which one says that it was reaped depends on the kernel.
                    || matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EINVAL)) =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        Ok(Self {
            channel: Some(channel),
            process,
            child: None,
            started: Instant::now(),
            served: true,
        })
    }

    fn start(arguments: &[String], kept: &Kept, go: Go) -> io::Result<Self> {
        let started = Instant::now();
        let name = crate::process::current_executable()?;
        let arguments = [&[SUPERVISED.to_owned()], arguments].concat();
        // Until the lease names it, whoever stops the daemon stops this process.
        let (channel, child) = Channel::start(name.as_os_str(), &arguments, Ends::WithThis)?;
        // It is this process's own child, so the number stays its own.
        let process = PinnedProcess::open_unreaped(child.id())?;
        let word = Word {
            go: Some(go),
            ..Word::default()
        };
        // One that already ended is seen to have by its process, and one that
        // was told nothing ends when the channel closes.
        let channel = channel.send(word, kept).is_ok().then_some(channel);
        Ok(Self {
            channel,
            process: Some(process),
            child: Some(child),
            started,
            served: false,
        })
    }

    /// Follows the daemon until it ends or needs no supervisor any more.
    fn watch(&mut self, kept: &mut Kept, arguments: &mut Vec<String>) -> io::Result<Ended> {
        loop {
            let watched = |descriptor| libc::pollfd {
                fd: descriptor,
                events: libc::POLLIN,
                revents: 0,
            };
            // Poll passes over a negative descriptor.
            let mut activity = [
                watched(self.channel.as_ref().map_or(-1, |own| own.0.as_raw_fd())),
                watched(
                    self.process
                        .as_ref()
                        .map_or(-1, |own| own.exit_readiness().as_raw_fd()),
                ),
            ];
            let timeout = match (&self.channel, &self.process) {
                (None, None) => return Ok(Ended::Died(None)),
                (None, Some(_)) => EXIT_TIMEOUT.as_millis() as libc::c_int,
                (Some(_), _) => -1,
            };
            match crate::descriptor::poll_with_slack(&mut activity, timeout, Duration::ZERO) {
                Ok(0) => return Ok(Ended::Unheard),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
            // What it said comes before that it ended.
            if activity[0].revents != 0
                && let Some(channel) = &self.channel
            {
                match channel.receive() {
                    Ok((word, _)) if word.leaving => return Ok(Ended::Leaving),
                    Ok((word, changed)) => {
                        if let Some(serving) = word.serving {
                            self.served = true;
                            *arguments = serving.arguments;
                        }
                        if let Some(changed) = changed {
                            *kept = changed;
                        }
                    }
                    Err(_) => self.channel = None,
                }
            } else if activity[1].revents != 0 {
                let status = self.child.as_mut().and_then(|child| child.wait().ok());
                return Ok(Ended::Died(status));
            }
        }
    }
}

/// Whether, and since when, a supervisor watches over a starting daemon.
#[derive(Default)]
pub enum Supervision {
    /// It is on its own.
    #[default]
    None,
    /// It starts a supervisor once it serves.
    Wanted,
    /// Its supervisor started it, because the one before it ended.
    Again(Successor),
}

/// The place of a daemon that ended, for the one that takes it.
pub struct Successor {
    channel: Channel,
    kept: Kept,
    go: Go,
}

impl Supervision {
    /// For a daemon that was started by anything but a supervisor.
    pub fn from_environment() -> Self {
        if AVAILABLE && std::env::var_os(SUPERVISOR_ENV).is_none_or(|value| value != "off") {
            Self::Wanted
        } else {
            Self::None
        }
    }

    /// For a daemon that was started with [`SUPERVISED`]. Waits until the one
    /// before it has ended. Call from the single-threaded entry point.
    pub fn from_supervisor() -> io::Result<Self> {
        daemon::seal_inherited_descriptors()?;
        crate::process::set_name(DAEMON_NAME);
        let channel = Channel::from_stdin()?;
        let (word, kept) = channel.receive()?;
        let (Some(go), Some(kept)) = (word.go, kept) else {
            return Err(invalid("the supervisor didn't say what to go on with"));
        };
        // From here on, being told to stop also means that no other is started.
        daemon::install_signal_handlers()?;
        // If this start fails, the next one goes on with the same.
        SERVICE.begin(channel.0.as_fd())?;
        Ok(Self::Again(Successor { channel, kept, go }))
    }

    pub(crate) fn successor(&self) -> Option<&Successor> {
        match self {
            Self::Again(successor) => Some(successor),
            Self::None | Self::Wanted => None,
        }
    }

    /// The daemon serves, so from now on it is started again when it ends
    /// unasked. `arguments` are what the next one needs of its own.
    pub(crate) fn serve(
        self,
        listener: &UnixListener,
        lease: &HostLease,
        arguments: Vec<String>,
    ) -> Option<Supervised> {
        let channel = match self {
            Self::None => return None,
            Self::Wanted if SERVICE.leaving() => return None,
            Self::Wanted => None,
            Self::Again(successor) => Some(successor.channel),
        };
        let begun = (|| {
            let kept = Kept {
                listener: listener.try_clone()?,
                lock: lease.copy()?,
            };
            let (watching, ended) = mpsc::channel();
            thread::Builder::new()
                .name("cagents-supervisor".into())
                .spawn(move || {
                    keep_supervised(&Serving { arguments }, &kept, channel);
                    // The lease and the listener are only the daemon's own
                    // again once these copies are closed too.
                    drop((kept, watching));
                })?;
            Ok::<_, io::Error>(Supervised { ended })
        })();
        begun
            .inspect_err(|error| {
                SERVICE.end();
                tracing::warn!(%error, "this daemon has no supervisor; if it ends unasked, it won't come back by itself");
            })
            .ok()
    }
}

impl Successor {
    pub(crate) fn acquire(
        &self,
        paths: &RuntimePaths,
        proof: &crate::model::HostSessionProof,
    ) -> Result<HostLease, daemon::PlatformError> {
        tracing::warn!(
            deaths = self.go.deaths,
            ended = self.go.ended.as_deref().unwrap_or("unknown"),
            "the daemon before this one ended unasked; this one takes its place"
        );
        let lease = HostLease::acquire_again(paths, proof, self.kept.lock.try_clone()?)?;
        // The lease names this daemon now. If the supervisor ends from here on,
        // the daemon starts another.
        end_with_parent(false)?;
        if daemon::termination_requested() {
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
    #[cfg(not(target_os = "macos"))]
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
        if let Err(error) = self.channel.send(Word::default(), &kept) {
            tracing::warn!(%error, "the supervisor doesn't have the new listener");
        }
        Ok(listener)
    }

    #[cfg(not(target_os = "macos"))]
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
fn keep_supervised(serving: &Serving, kept: &Kept, mut channel: Option<Channel>) {
    let mut ended_soon = 0;
    loop {
        let started = Instant::now();
        if let Err(error) = stay_supervised(serving, kept, channel.take()) {
            tracing::warn!(%error, "the daemon's supervisor could not be started");
        }
        if SERVICE.leaving() {
            return;
        }
        ended_soon = if started.elapsed() < SOON {
            ended_soon + 1
        } else {
            1
        };
        if ended_soon == SUPERVISOR_LIMIT {
            SERVICE.end();
            tracing::warn!(
                "{SUPERVISOR_LIMIT} supervisors in a row ended; if this daemon ends unasked, it won't come back by itself"
            );
            return;
        }
        tracing::warn!("the daemon's supervisor ended; starting another");
        thread::sleep(PAUSES[ended_soon as usize]);
        if SERVICE.leaving() {
            return;
        }
    }
}

/// Returns once the supervisor has ended.
fn stay_supervised(serving: &Serving, kept: &Kept, channel: Option<Channel>) -> io::Result<()> {
    let (channel, child) = match channel {
        Some(channel) => (channel, None),
        None => {
            let (channel, child) = Channel::start(
                "cagents-keeper".as_ref(),
                &[SUPERVISE.to_owned()],
                Ends::ByItself,
            )?;
            (channel, Some(child))
        }
    };
    let word = Word {
        serving: Some(serving.clone()),
        ..Word::default()
    };
    let told = channel.send(word, kept);
    if told.is_ok() {
        // Only now can the word that the daemon is leaving follow.
        SERVICE.begin(channel.0.as_fd())?;
        while channel.receive().is_ok() {}
    }
    drop(channel);
    if let Some(mut child) = child {
        child.wait()?;
    }
    told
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

    #[test]
    fn a_later_word_is_read_without_what_is_new_in_it() {
        let word: Word =
            serde_json::from_str(r#"{"serving":{"arguments":["--a"],"new":1},"other":{}}"#)
                .unwrap();
        assert_eq!(word.serving.unwrap().arguments, ["--a"]);
        assert!(!word.leaving);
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
}
