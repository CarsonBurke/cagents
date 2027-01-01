//! A bridge that becomes another version of itself without its window
//! noticing.
//!
//! A window's session with a device can last for weeks, across many updates of
//! the device. The bridge that serves it need not be of the version that runs
//! there, but one that stayed for good would keep its version's folder on the
//! disk and never get what later versions repair. So once the command it was
//! started as leads to another program, the bridge replaces itself with that
//! one by `exec`: the process, its pipes to SSH and the sockets of its open
//! streams stay, and what is in memory goes along in a file.
//!
//! That program first has to go on with an empty session, in a process of its
//! own. While it can't, being too old or unable to run here, the bridge stays
//! what it is and tries again ever more rarely. Should the handover itself
//! fail, the session ends and the window makes another, as after any lost
//! connection.

use super::*;
use std::{
    ffi::OsString,
    io::{Seek, SeekFrom},
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
    sync::mpsc::TryRecvError,
};

/// The argument that names the descriptor of a session to go on with. The
/// next version is given it, so it stays.
const CARRY: &str = "--carry";
/// How long a program may take to go on with an empty session.
const REHEARSAL: Duration = Duration::from_secs(20);
/// How long after a program couldn't go on with a session it is tried again.
/// It may have been for want of memory or of time while an update kept the
/// computer busy, so it is; but it may be for good, so each wait is longer.
const RETRY: Duration = Duration::from_secs(60);
const LONGEST_RETRY: Duration = Duration::from_secs(60 * 60);
/// The most bytes in one part of a note. More than a session can hold is no
/// session.
const NOTE_LIMIT: usize = 4 * 1024 * 1024;

/// What goes along besides bytes: a JSON object, its length before it as four
/// bytes, big-endian, and after it the bytes whose numbers it gives, in the
/// order of its fields. The other version may be later or earlier, so fields
/// are only ever added, each with a default for when it is missing.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Note {
    /// Bytes read from the window that are part of a frame.
    arrived: usize,
    /// Bytes the window has yet to be sent.
    leaving: usize,
    pings: bool,
    greeted: bool,
    streams: Vec<Stream>,
    /// The file the previous bridge tried. A launcher can run another
    /// executable under its own name, so their inodes need not agree.
    tried: Option<Identity>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Stream {
    id: u32,
    /// Its connection to the daemon, open under the same number.
    descriptor: RawFd,
    /// Bytes the daemon has yet to be given.
    arrived: usize,
    credit: usize,
    consumed: usize,
    read_done: bool,
    peer_done: bool,
    write_done: bool,
}

impl Bridged {
    /// Writes down the session, whose descriptors keep their numbers.
    fn write_down(&self, tried: Option<Identity>) -> io::Result<File> {
        debug_assert!(self.outbound.packer.is_none(), "it isn't all in `bytes`");
        let streams = self.relays.iter().map(|(&id, relay)| Stream {
            id,
            descriptor: relay.socket.as_raw_fd(),
            arrived: relay.inbound.len(),
            credit: relay.credit,
            consumed: relay.consumed,
            read_done: relay.read_done,
            peer_done: relay.peer_done,
            write_done: relay.write_done,
        });
        let note = Note {
            arrived: self.decoder.rest().len(),
            leaving: self.outbound.bytes.len(),
            pings: self.pings,
            greeted: self.greeted,
            streams: streams.collect(),
            tried,
        };
        let words = serde_json::to_vec(&note)?;
        let waiting = note.streams.iter().map(|stream| stream.arrived);
        let mut parts = waiting.chain([words.len(), note.arrived, note.leaving]);
        if parts.any(|part| part > NOTE_LIMIT) {
            return Err(io::Error::other("more is under way than can be handed on"));
        }
        let mut bytes = Vec::from((words.len() as u32).to_be_bytes());
        bytes.extend(words);
        bytes.extend(self.decoder.rest());
        bytes.extend(&self.outbound.bytes);
        for stream in &note.streams {
            bytes.extend(&self.relays[&stream.id].inbound);
        }
        let mut file = tempfile::tempfile()?;
        file.write_all(&bytes)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    /// The session that `file` describes.
    ///
    /// # Safety
    ///
    /// The descriptors it names belong to nothing else in this process.
    unsafe fn read_back(
        mut file: File,
        input: File,
        output: File,
    ) -> io::Result<(Self, Option<Identity>)> {
        let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
        let mut take = |count: usize| {
            if count > NOTE_LIMIT {
                return Err(invalid("a session larger than any"));
            }
            let mut bytes = vec![0; count];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        };
        let length = u32::from_be_bytes(take(4)?.try_into().unwrap());
        let note: Note = serde_json::from_slice(&take(length as usize)?)?;
        let mut decoder = Decoder::default();
        decoder.extend(&take(note.arrived)?);
        let outbound = Outbound {
            bytes: take(note.leaving)?.into(),
            ..Outbound::default()
        };
        let mut relays = HashMap::new();
        for stream in note.streams {
            if stream.descriptor <= libc::STDERR_FILENO {
                return Err(invalid("a stream without a connection"));
            }
            // SAFETY: the caller's promise.
            let socket = unsafe { OwnedFd::from_raw_fd(stream.descriptor) };
            keep_on_exec(&socket, false)?;
            relays.insert(
                stream.id,
                Relay {
                    inbound: take(stream.arrived)?.into(),
                    credit: stream.credit.min(WINDOW),
                    consumed: stream.consumed,
                    read_done: stream.read_done,
                    peer_done: stream.peer_done,
                    write_done: stream.write_done,
                    ..Relay::new(UnixStream::from(socket))?
                },
            );
        }
        Ok((
            Self {
                input,
                output,
                decoder,
                outbound,
                relays,
                greeted: note.greeted,
                pings: note.pings,
            },
            note.tried,
        ))
    }
}

/// Whether a program this process becomes still has `descriptor`.
fn keep_on_exec(descriptor: &impl AsRawFd, keep: bool) -> io::Result<()> {
    let flags = if keep { 0 } else { libc::FD_CLOEXEC };
    // SAFETY: the descriptor is borrowed for the call, which takes a number.
    if unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, flags) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Which file a path leads to.
type Identity = (u64, u64);

fn identity(path: &Path) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).map(|metadata| (metadata.dev(), metadata.ino()))
}

/// The program that the command this bridge was started as leads to, which an
/// update makes another one.
struct Installed {
    program: PathBuf,
    /// Where it led when this bridge started.
    running: Option<Identity>,
}

impl Installed {
    fn new(program: PathBuf, tried: Option<Identity>) -> Self {
        // An update may already have replaced the command by the time we
        // first look. Start with the image the kernel actually loaded.
        #[cfg(target_os = "linux")]
        let image = identity(Path::new("/proc/self/exe"));
        #[cfg(target_os = "macos")]
        let image = crate::process::mapped_region_identity(
            std::process::id(),
            serve_stdio as *const () as usize as u64,
        );
        let command = identity(&program).ok();
        let image = image.ok();
        // If a launcher preserved its name, remember that we already
        // handed the session to it. A launcher that used the executable's
        // own name needs no such exception.
        let running = if command == image && image.is_some() {
            image
        } else {
            tried.or(image).or(command)
        };
        Self { program, running }
    }

    /// Another program than the one that runs. One that is gone for the moment
    /// is about to be one.
    fn other(&self) -> Option<Identity> {
        let now = identity(&self.program).ok()?;
        self.running
            .is_some_and(|running| running != now)
            .then_some(now)
    }
}

/// Finds out whether the installed program can go on with this session, and
/// lets it.
struct Successor {
    installed: Arc<Installed>,
    arguments: Vec<OsString>,
    /// The last other program that was tried.
    tried: Option<Identity>,
    /// When to try that one again, and how long to wait after that.
    again: Instant,
    pause: Duration,
    rehearsal: Option<Rehearsal>,
}

/// A program that goes on with an empty session, and whether it could.
struct Rehearsal {
    child: Arc<Mutex<Child>>,
    outcome: mpsc::Receiver<bool>,
}

impl Rehearsal {
    /// Watched by a thread, since the session may have nothing to do for days.
    fn watch(child: Child) -> io::Result<Self> {
        let child = Arc::new(Mutex::new(child));
        let (sender, outcome) = mpsc::channel();
        let rehearsal = Self {
            child: child.clone(),
            outcome,
        };
        let until = Instant::now() + REHEARSAL;
        thread::Builder::new()
            .name("cagents-bridge-rehearsal".into())
            .spawn(move || {
                let went_on = loop {
                    match lock(&child).try_wait() {
                        Ok(Some(status)) => break status.success(),
                        Ok(None) if Instant::now() < until => {}
                        Ok(None) | Err(_) => break false,
                    }
                    thread::sleep(Duration::from_millis(20));
                };
                end(&child);
                let _ = sender.send(went_on);
            })?;
        Ok(rehearsal)
    }
}

impl Drop for Rehearsal {
    fn drop(&mut self) {
        end(&self.child);
    }
}

fn lock(child: &Mutex<Child>) -> std::sync::MutexGuard<'_, Child> {
    child.lock().unwrap_or_else(|p| p.into_inner())
}

/// Ends `child` unless it has ended.
fn end(child: &Mutex<Child>) {
    let mut child = lock(child);
    let _ = child.kill();
    let _ = child.wait();
}

impl Successor {
    fn new(installed: Arc<Installed>, arguments: Vec<OsString>) -> Self {
        Self {
            installed,
            arguments,
            tried: None,
            again: Instant::now(),
            pause: RETRY,
            rehearsal: None,
        }
    }

    /// Whether another program is there and can go on with a session. Never
    /// waits: the answer comes at a later call.
    fn ready(&mut self) -> bool {
        if let Some(rehearsal) = &self.rehearsal {
            let went_on = match rehearsal.outcome.try_recv() {
                Err(TryRecvError::Empty) => return false,
                outcome => outcome.unwrap_or(false),
            };
            self.rehearsal = None;
            if !went_on {
                tracing::info!(program = %self.installed.program.display(), "the installed cagents can't go on with this session; this one stays for now");
            }
            return went_on;
        }
        self.rehearsal = self.try_replacement();
        false
    }

    fn try_replacement(&mut self) -> Option<Rehearsal> {
        let now = self.installed.other()?;
        if self.tried != Some(now) {
            self.tried = Some(now);
            self.pause = RETRY;
        } else if Instant::now() < self.again {
            return None;
        }
        self.again = Instant::now() + self.pause;
        self.pause = (self.pause * 2).min(LONGEST_RETRY);
        self.rehearse()
            .inspect_err(|error| tracing::info!(%error, "the installed cagents doesn't start"))
            .ok()
    }

    /// Lets the program go on with a session that has no streams and whose
    /// window is gone, which it ends at once.
    fn rehearse(&self) -> io::Result<Rehearsal> {
        let null = || File::options().read(true).write(true).open("/dev/null");
        let session = Bridged {
            greeted: true,
            ..Bridged::new(null()?, null()?)
        };
        // Its standard error carries the session, since a child is given no
        // other descriptor. What it may say there is of no use to anyone.
        let child = self
            .command(libc::STDERR_FILENO)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(session.write_down(self.tried)?)
            .spawn()?;
        Rehearsal::watch(child)
    }

    fn command(&self, session: RawFd) -> Command {
        let mut command = Command::new(&self.installed.program);
        command
            .args(&self.arguments)
            .arg(CARRY)
            .arg(session.to_string());
        command
    }

    /// Becomes the program and goes on with `session`. Returns only if that
    /// fails, with the session as it was.
    fn become_with(&self, session: &Bridged) -> io::Error {
        // What was being opened may have taken a while.
        if self.installed.other() != self.tried {
            return io::Error::other("it was replaced again since it was tried");
        }
        let file = match session.write_down(self.tried) {
            Ok(file) => file,
            Err(error) => return error,
        };
        let kept = |keep: bool| -> io::Result<()> {
            keep_on_exec(&file, keep)?;
            session
                .relays
                .values()
                .try_for_each(|relay| keep_on_exec(&relay.socket, keep))
        };
        let error = match kept(true) {
            Ok(()) => {
                let error = self.command(file.as_raw_fd()).exec();
                // `exec` prepared the process for the other program, where a
                // write to a socket whose other end closed is deadly.
                // SAFETY: sets a disposition; no handler of ours is replaced.
                unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
                error
            }
            Err(error) => error,
        };
        let _ = kept(false);
        error
    }
}

/// The device side's session, from `cagents daemon bridge --multiplex`:
/// `carried` is the descriptor of one that another version goes on with here.
pub(in crate::device) fn serve_stdio(carried: Option<RawFd>) -> io::Result<()> {
    bridge_preflight()?;
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    // stdout carries frames only; nothing else in this process writes it.
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let (mut session, tried) = match carried {
        // SAFETY: the version that started this one passed them on for this,
        // and nothing here has used any before.
        Some(descriptor) => unsafe { Bridged::read_back(note(descriptor)?, input, output)? },
        None => (Bridged::new(input, output), None),
    };
    // The command the window runs, as it would find it now: an upgrade that
    // repoints a link to a new version is seen as well as one that replaces
    // the file.
    let program = invoked_executable().map_or_else(std::env::current_exe, Ok)?;
    let installed = Arc::new(Installed::new(program, tried));
    let arguments = std::env::args_os()
        .skip(1)
        .take_while(|argument| argument != CARRY)
        .collect();
    let mut successor = Successor::new(installed.clone(), arguments);
    // An Open can arrive before even the first ping. If a launcher
    // preserved its name, reconnecting would see the same mismatch and
    // nobody would start the daemon. Hand over the unsent greeting first.
    // Leave time for the greeting if the replacement doesn't answer, and
    // never start a rehearsal from a rehearsal.
    if carried.is_none()
        && let Some(rehearsal) = successor.try_replacement()
        && rehearsal
            .outcome
            .recv_timeout(CONNECT_TIMEOUT / 3)
            .unwrap_or(false)
    {
        drop(rehearsal);
        let error = successor.become_with(&session);
        tracing::warn!(%error, "could not start the installed bridge");
    }
    let open: Open = Arc::new(move || open_stream(&installed));
    while let Some(going_on) = serve(session, open.clone(), || successor.ready())? {
        session = going_on;
        let error = successor.become_with(&session);
        tracing::warn!(%error, "could not hand this session on to the installed cagents");
    }
    Ok(())
}

/// The file under the number `descriptor`, taken over unless it is standard
/// error, which a rehearsal has it as and which stays in use.
///
/// # Safety
///
/// Nothing else in this process owns it.
unsafe fn note(descriptor: RawFd) -> io::Result<File> {
    if descriptor == libc::STDERR_FILENO {
        return Ok(File::from(io::stderr().as_fd().try_clone_to_owned()?));
    }
    // SAFETY: the caller's promise.
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

fn open_stream(installed: &Installed) -> Result<UnixStream, Refusal> {
    connect_bridged_daemon(|| installed.other().is_some()).map_err(|error| {
        if daemon_absent(&error) {
            Refusal::Absent
        } else if error
            .get_ref()
            .is_some_and(|cause| cause.is::<BridgeReplaced>())
        {
            Refusal::Stale
        } else if let Some(transition) = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<DaemonTransitioning>())
        {
            Refusal::Transitioning {
                reservation_only: transition.reservation_only,
            }
        } else {
            Refusal::Failed(error.to_string())
        }
    })
}

/// Where the name this process was started by leads: the path given, or the
/// first match on `PATH` as the login shell found it.
fn invoked_executable() -> Option<PathBuf> {
    let invoked = PathBuf::from(std::env::args_os().next()?);
    if invoked.components().count() > 1 {
        return Some(invoked);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|directory| directory.join(&invoked))
        .find(|candidate| {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

#[cfg(test)]
mod tests;
