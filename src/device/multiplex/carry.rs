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
//! own. One that can't, being too old or unable to run here, is left alone and
//! the bridge stays what it is. Should the handover itself fail, the session
//! ends and the window makes another, as after any lost connection.

use super::*;
use std::{
    ffi::OsString,
    io::{Seek, SeekFrom},
    os::{
        fd::{FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Stdio},
};

/// The argument that names the descriptor of a session to go on with. The
/// next version is given it, so it stays.
const CARRY: &str = "--carry";
/// How long a program may take to go on with an empty session.
const REHEARSAL: Duration = Duration::from_secs(20);
/// More than a session can hold is no session.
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
    fn write_down(&self) -> io::Result<File> {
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
        };
        let words = serde_json::to_vec(&note)?;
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
    unsafe fn read_back(mut file: File, input: File, output: File) -> io::Result<Self> {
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
        Ok(Self {
            input,
            output,
            decoder,
            outbound,
            relays,
            greeted: note.greeted,
            pings: note.pings,
        })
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
struct Successor {
    program: PathBuf,
    arguments: Vec<OsString>,
    /// The last one looked at, at first the one that runs.
    seen: Identity,
    rehearsal: Option<Rehearsal>,
}

struct Rehearsal {
    child: Child,
    until: Instant,
}

impl Successor {
    fn new(program: PathBuf, arguments: Vec<OsString>) -> io::Result<Self> {
        let seen = identity(&program)?;
        Ok(Self {
            program,
            arguments,
            seen,
            rehearsal: None,
        })
    }

    /// Whether another program is there and can go on with a session. Never
    /// waits: the answer comes at a later call.
    fn ready(&mut self) -> bool {
        if let Some(rehearsal) = &mut self.rehearsal {
            let went_on = match rehearsal.child.try_wait() {
                Ok(None) if Instant::now() < rehearsal.until => return false,
                Ok(None) | Err(_) => {
                    let _ = rehearsal.child.kill();
                    let _ = rehearsal.child.wait();
                    false
                }
                Ok(Some(status)) => status.success(),
            };
            self.rehearsal = None;
            if !went_on {
                tracing::info!(program = %self.program.display(), "the installed cagents can't go on with this session; this one stays");
            }
            // It may have been replaced again meanwhile.
            return went_on && identity(&self.program).is_ok_and(|now| now == self.seen);
        }
        // One that is gone for the moment is about to be another.
        let Ok(now) = identity(&self.program) else {
            return false;
        };
        if now != self.seen {
            self.seen = now;
            match self.rehearse() {
                Ok(rehearsal) => self.rehearsal = Some(rehearsal),
                Err(error) => tracing::info!(%error, "the installed cagents doesn't start"),
            }
        }
        false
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
            .stderr(session.write_down()?)
            .spawn()?;
        Ok(Rehearsal {
            child,
            until: Instant::now() + REHEARSAL,
        })
    }

    fn command(&self, session: RawFd) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.arguments)
            .arg(CARRY)
            .arg(session.to_string());
        command
    }

    /// Becomes the program and goes on with `session`. Returns only if that
    /// fails, with the session as it was.
    fn become_with(&self, session: &Bridged) -> io::Error {
        let file = match session.write_down() {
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

impl Drop for Successor {
    fn drop(&mut self) {
        if let Some(mut rehearsal) = self.rehearsal.take() {
            let _ = rehearsal.child.kill();
            let _ = rehearsal.child.wait();
        }
    }
}

/// The device side's session, from `cagents daemon bridge --multiplex`:
/// `carried` is the descriptor of one that another version goes on with here.
pub(in crate::device) fn serve_stdio(carried: Option<RawFd>) -> io::Result<()> {
    bridge_preflight()?;
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    // stdout carries frames only; nothing else in this process writes it.
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut session = match carried {
        // SAFETY: the version that started this one passed them on for this,
        // and nothing here has used any before.
        Some(descriptor) => unsafe { Bridged::read_back(note(descriptor)?, input, output)? },
        None => Bridged::new(input, output),
    };
    // The command the window runs, as it would find it now: an upgrade that
    // repoints a link to a new version is seen as well as one that replaces
    // the file.
    let program = invoked_executable().map_or_else(std::env::current_exe, Ok)?;
    let arguments = std::env::args_os()
        .skip(1)
        .take_while(|argument| argument != CARRY)
        .collect();
    let mut successor = Successor::new(program, arguments)?;
    while let Some(open) = serve(session, Arc::new(open_stream), || successor.ready())? {
        session = open;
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

fn open_stream() -> Result<UnixStream, Refusal> {
    connect_bridged_daemon().map_err(|error| {
        if daemon_absent(&error) {
            Refusal::Absent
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
