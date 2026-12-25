//! How a native provider ended, kept for the daemon to say. The provider talks
//! to the daemon directly, so only its holder can keep what it prints as
//! errors and learn how it exits. The holder notes both in a private file
//! beside its record, where a daemon that started since finds them too. The
//! holder's messages carry none of it: a daemon or a holder of another version
//! only finds no note.

use crate::{
    chat::runtime::STDERR_KEPT,
    daemon::{
        holder_registry::{self as registry, Process, Record},
        owned_children::OwnedChildren,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::VecDeque,
    io::{self, PipeReader, Read, Write},
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// A holder with this capability notes how its provider ended.
pub(super) const CAPABILITY: &str = "provider-exit-1";
/// How long a note may follow the provider's end: a launcher first notices
/// that its server went, and then ends the same way.
const NOTE_GRACE: Duration = Duration::from_secs(2);
/// What is read of a provider's last words once it has ended. More than a
/// pipe holds, so only work it left running can still be writing by then.
const LAST_READ: usize = 1 << 20;

/// How a provider ended, as far as it is known.
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::chat) struct ProviderExit {
    /// `None` when its holder didn't note it, as an older one doesn't.
    pub(in crate::chat) status: Option<ExitStatus>,
    /// The end of what it printed as errors, at most [`STDERR_KEPT`] bytes.
    pub(in crate::chat) stderr: Vec<u8>,
}

/// Leads the note, on a line of its own before the bytes of stderr.
#[derive(Serialize, Deserialize)]
struct Header {
    holder: Process,
    /// As `wait` encodes it.
    status: i32,
}

/// The end of what a provider prints as errors, read as it is printed.
struct Tail {
    pipe: PipeReader,
    kept: VecDeque<u8>,
}

impl Tail {
    /// Reads once without waiting: `Ok(0)` once nobody can write any more,
    /// and `WouldBlock` while there is nothing to read.
    fn read(&mut self) -> io::Result<usize> {
        let mut bytes = [0; 8 * 1024];
        let count = self.pipe.read(&mut bytes)?;
        self.kept.extend(&bytes[..count]);
        let excess = self.kept.len().saturating_sub(STDERR_KEPT);
        self.kept.drain(..excess);
        Ok(count)
    }
}

fn lock(tail: &Mutex<Tail>) -> MutexGuard<'_, Tail> {
    tail.lock().unwrap_or_else(|error| error.into_inner())
}

/// Keeps reading, so a provider never waits for room to print an error, until
/// nothing can print there any more. It sleeps while nothing is printed.
fn follow(tail: &Mutex<Tail>) {
    let fd = lock(tail).pipe.as_raw_fd();
    loop {
        let mut readable = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the caller's tail keeps the descriptor open. The lock isn't
        // held here: the holder reads the last words itself, and never waits
        // for a provider to print more.
        unsafe { libc::poll(&mut readable, 1, -1) };
        match lock(tail).read() {
            Ok(0) => return,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return,
        }
    }
}

/// The holder's side: what its provider prints as errors, and whether its
/// end was noted.
pub(super) struct Watch {
    /// `None` when it could not be captured, and so was discarded.
    tail: Option<Arc<Mutex<Tail>>>,
    noted: Cell<bool>,
}

impl Watch {
    /// The watch, and where its provider is to print errors. The caller
    /// blocks SIGCHLD first, so the reading thread never takes one.
    pub(super) fn new() -> (Self, Stdio) {
        let (tail, stderr) = match Self::capture() {
            Ok((tail, stderr)) => (Some(tail), stderr),
            Err(error) => {
                eprintln!("Native holder could not capture provider errors: {error}");
                (None, Stdio::null())
            }
        };
        let noted = Cell::new(false);
        (Self { tail, noted }, stderr)
    }

    fn capture() -> io::Result<(Arc<Mutex<Tail>>, Stdio)> {
        let (pipe, stderr) = io::pipe()?;
        // SAFETY: the pipe's own descriptor, live for both calls.
        unsafe {
            let flags = libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL);
            if flags == -1
                || libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
        let tail = Arc::new(Mutex::new(Tail {
            pipe,
            kept: VecDeque::new(),
        }));
        let followed = tail.clone();
        std::thread::Builder::new()
            .name("provider-stderr".into())
            .spawn(move || follow(&followed))?;
        Ok((tail, stderr.into()))
    }

    /// Notes how the provider ended, once, when it has.
    pub(super) fn observe(&self, children: &OwnedChildren, record: &Record, directory: &Path) {
        if self.noted.get() {
            return;
        }
        let Some(status) = children.provider_exit() else {
            return;
        };
        match self.note(status, record, directory) {
            Ok(()) => self.noted.set(true),
            // The chat then says that it stopped, without saying how.
            Err(error) => eprintln!("Native holder could not note its provider's exit: {error}"),
        }
    }

    /// The daemon confirmed a live server, so an earlier end was only that of
    /// the launcher which started it.
    pub(super) fn confirmed(&self, record: &Record, directory: &Path) {
        if self.noted.replace(false) {
            let _ = std::fs::remove_file(registry::exit_note(directory, record.terminal));
        }
    }

    fn note(&self, status: ExitStatus, record: &Record, directory: &Path) -> io::Result<()> {
        use crate::fs_safety::{self, Root};

        let mut note = serde_json::to_vec(&Header {
            holder: record.holder.clone(),
            status: status.into_raw(),
        })?;
        note.push(b'\n');
        if let Some(tail) = &self.tail {
            let mut tail = lock(tail);
            let mut last = 0;
            while last < LAST_READ {
                match tail.read() {
                    Ok(0) => break,
                    Ok(count) => last += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            note.extend(&tail.kept);
        }
        let name = registry::exit_note(directory, record.terminal);
        let name = name.file_name().unwrap_or_default();
        // Renamed into place, so a daemon never reads part of one.
        let directory = Root::open_local(directory)?;
        let (mut file, temporary) =
            fs_safety::create_temporary_in(&directory, 0o600).map_err(io::Error::other)?;
        let result = file.write_all(&note).and_then(|()| {
            fs_safety::rename_within(&directory, &temporary, name).map_err(io::Error::other)
        });
        if result.is_err() {
            let _ = fs_safety::unlink_within(&directory, &temporary);
        }
        result
    }
}

/// How `record`'s provider ended, once `server` has, waiting a moment for its
/// holder to note it. `None` while the server runs on.
pub(super) fn of(record: &Record, server: &Process, grace: Duration) -> Option<ProviderExit> {
    if !server.exits_within(grace) {
        return None;
    }
    if !super::cleanup::supports_capability(record, CAPABILITY) {
        return Some(ProviderExit::default());
    }
    let Ok(directory) = registry::directory(record.kind) else {
        return Some(ProviderExit::default());
    };
    let deadline = Instant::now() + NOTE_GRACE;
    loop {
        // Before reading: a holder that has ended notes nothing afterwards.
        let last = record.holder.exited() || Instant::now() >= deadline;
        if let Some(exit) = read(record, &directory) {
            return Some(exit);
        }
        if last {
            return Some(ProviderExit::default());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What a daemon that finds `record`'s provider already ended says of it.
pub fn exit_report(record: &Record, server: Option<&Process>) -> String {
    let exit = of(record, server.unwrap_or(&record.root), Duration::ZERO).unwrap_or_default();
    crate::chat::runtime::with_printed_errors(
        crate::chat::runtime::native_exit_report(exit.status, None),
        &exit.stderr,
    )
}

/// The first line of [`exit_report`]. What the provider printed can hold paths
/// and secrets, so this is what a daemon may log or save.
pub fn exit_status_report(record: &Record, server: Option<&Process>) -> String {
    let exit = of(record, server.unwrap_or(&record.root), Duration::ZERO).unwrap_or_default();
    crate::chat::runtime::native_exit_report(exit.status, None)
}

/// The note of `record`'s own holder, if it left one.
fn read(record: &Record, directory: &Path) -> Option<ProviderExit> {
    const HEADER: usize = 4096;
    let path = registry::exit_note(directory, record.terminal);
    let (file, _) = crate::secure_file::open_owned_regular_file_readonly(&path).ok()?;
    let mut note = Vec::new();
    file.take((HEADER + STDERR_KEPT) as u64)
        .read_to_end(&mut note)
        .ok()?;
    let line = note.iter().position(|&byte| byte == b'\n')?;
    let header: Header = serde_json::from_slice(&note[..line]).ok()?;
    (header.holder == record.holder).then(|| ProviderExit {
        status: Some(ExitStatus::from_raw(header.status)),
        stderr: note.split_off(line + 1),
    })
}
