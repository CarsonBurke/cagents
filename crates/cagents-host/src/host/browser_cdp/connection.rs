//! An agent's CDP connection: one thread that reads its messages into the
//! hub and writes it what the hub queued, never waiting on either side.

use std::{
    io,
    net::TcpStream,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use tungstenite::{
    Message, WebSocket,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

use super::{
    Bridge,
    endpoint::Grant,
    hub::{Budget, ClientLink, Outgoing},
};

/// Messages that may wait for the agent to read them before its connection
/// is closed as too slow.
const QUEUE: usize = 4096;

/// Serves an admitted connection until it closes.
pub(super) fn serve(bridge: &Arc<Bridge>, grant: Grant, mut socket: WebSocket<TcpStream>) {
    let controls = match grant {
        Grant::Lineage { lineage, .. } => match bridge.controls(lineage) {
            Ok(controls) => controls,
            Err(error) => {
                tracing::warn!(%error, "could not read which browser panes an agent controls");
                close(
                    &mut socket,
                    CloseCode::Error,
                    "The daemon could not read your browser panes",
                );
                return;
            }
        },
        Grant::Person => Default::default(),
    };
    let Ok(wake) = Wake::new() else {
        close(
            &mut socket,
            CloseCode::Error,
            "The daemon could not serve this connection",
        );
        return;
    };
    let wake = Arc::new(wake);
    if socket.get_ref().set_nonblocking(true).is_err() {
        return;
    }
    let (sender, outgoing) = mpsc::sync_channel(QUEUE);
    let overflow = Arc::new(AtomicBool::new(false));
    let directory = bridge.directory(grant);
    let waking = wake.clone();
    let queued = Budget::default();
    let key = bridge.hub().add_client(
        grant,
        directory,
        controls,
        ClientLink {
            sender,
            overflow: overflow.clone(),
            wake: Box::new(move || waking.wake()),
            queued: queued.clone(),
        },
    );
    let Some(key) = key else {
        close(
            &mut socket,
            CloseCode::Again,
            "This agent already holds as many browser connections as it may; close one first",
        );
        return;
    };
    // Its view of who controls each pane is read again, now that it waits.
    bridge.owners_changed();
    tracing::info!(client = key, "an agent connected to drive browser panes");
    let ended = run(
        bridge,
        key,
        &mut socket,
        &outgoing,
        &wake,
        &overflow,
        &queued,
    );
    bridge.hub().remove_client(key);
    if let Some(reason) = ended {
        close(&mut socket, CloseCode::Policy, &reason);
    }
    tracing::info!(client = key, "an agent's browser connection ended");
}

/// Relays until the connection ends; the reason to close it with, if the
/// daemon ends it.
fn run(
    bridge: &Arc<Bridge>,
    key: super::hub::ClientKey,
    socket: &mut WebSocket<TcpStream>,
    outgoing: &mpsc::Receiver<Outgoing>,
    wake: &Wake,
    overflow: &AtomicBool,
    queued: &Budget,
) -> Option<String> {
    let mut flushing = false;
    loop {
        wake.clear();
        if overflow.load(Ordering::Acquire) {
            return Some("This connection fell too far behind the browser".into());
        }
        loop {
            let text = match outgoing.try_recv() {
                Ok(Outgoing::Text(text)) => text,
                Ok(Outgoing::Close(reason)) => return Some(reason),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return None,
            };
            queued.give(text.len());
            match socket.write(Message::text(text)) {
                Ok(()) => flushing = true,
                Err(tungstenite::Error::WriteBufferFull(_)) => {
                    return Some("This connection fell too far behind the browser".into());
                }
                Err(error) if would_block(&error) => flushing = true,
                Err(_) => return None,
            }
        }
        if flushing {
            match socket.flush() {
                Ok(()) => flushing = false,
                Err(error) if would_block(&error) => {}
                Err(_) => return None,
            }
        }
        // Bounded, so a flood of commands can't starve what waits to go out.
        // What it reads ahead is buffered where a poll can't see it, so it
        // only waits once a read would block.
        let mut drained = false;
        for _ in 0..256 {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    let work = bridge.hub().client_message(key, text.as_str());
                    if let Some(work) = work {
                        bridge.run(work);
                    }
                }
                Ok(Message::Binary(bytes)) => {
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    let work = bridge.hub().client_message(key, text);
                    if let Some(work) = work {
                        bridge.run(work);
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {
                    // A ping's pong waits to be flushed.
                    flushing = true;
                }
                Err(error) if would_block(&error) => {
                    drained = true;
                    break;
                }
                Err(_) => return None,
            }
        }
        if drained {
            wait(socket.get_ref(), wake, flushing);
        }
    }
}

fn would_block(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Io(error) if error.kind() == io::ErrorKind::WouldBlock)
}

/// Sleeps until the agent sends, its socket has room for what waits, or the
/// hub queued something.
fn wait(socket: &TcpStream, wake: &Wake, flushing: bool) {
    let mut fds = [
        libc::pollfd {
            fd: socket.as_raw_fd(),
            events: libc::POLLIN | if flushing { libc::POLLOUT } else { 0 },
            revents: 0,
        },
        libc::pollfd {
            fd: wake.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: polling two descriptors this thread holds open.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
}

fn close(socket: &mut WebSocket<TcpStream>, code: CloseCode, reason: &str) {
    let _ = socket.get_ref().set_nonblocking(false);
    let _ = socket
        .get_ref()
        .set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = socket.close(Some(CloseFrame {
        code,
        reason: reason.chars().take(120).collect::<String>().into(),
    }));
    let _ = socket.flush();
}

/// An eventfd the hub signals when it queued a message.
struct Wake(OwnedFd);

impl Wake {
    fn new() -> io::Result<Self> {
        // SAFETY: eventfd returns a new descriptor or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: just created, owned by nothing else.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn wake(&self) {
        let one = 1u64;
        // SAFETY: an eight-byte write to an eventfd this owns.
        unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), 8) };
    }

    fn clear(&self) {
        let mut count = 0u64;
        // SAFETY: an eight-byte read from a nonblocking eventfd this owns.
        unsafe { libc::read(self.0.as_raw_fd(), (&raw mut count).cast(), 8) };
    }
}
