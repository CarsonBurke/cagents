//! An agent's CDP connection: one thread that reads its messages into the
//! hub and writes it what the hub queued, never waiting on either side.

use std::{
    io::{self, Read, Write},
    net::TcpStream,
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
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
    hub::{Budget, ClientKey, ClientLink, Outgoing, path_fault},
};

/// Messages that may wait for the agent to read them before its connection
/// is closed as too slow.
const QUEUE: usize = 4096;

/// The agent at the other end, whose relative paths are taken from
/// `directory`.
struct Agent {
    key: ClientKey,
    directory: Option<PathBuf>,
}

impl Agent {
    /// Gives the hub a message the agent sent. What the message names on disk
    /// is looked at first: that can hang, and must hold up only this agent.
    fn sent(&self, bridge: &Arc<Bridge>, text: &str) {
        let fault = path_fault(text, self.directory.as_deref());
        let work = bridge.hub().client_message(self.key, text, fault);
        if let Some(work) = work {
            bridge.run(work);
        }
    }
}

/// Serves an admitted connection until it closes.
pub(super) fn serve(bridge: &Arc<Bridge>, grant: Grant, mut socket: WebSocket<TcpStream>) {
    struct ForgetApproval<'a> {
        bridge: &'a Bridge,
        grant: Grant,
    }
    impl Drop for ForgetApproval<'_> {
        fn drop(&mut self) {
            self.bridge.forget_approved_grant(self.grant);
        }
    }
    let _forget = ForgetApproval { bridge, grant };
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
        directory.clone(),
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
        &Agent { key, directory },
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
    agent: &Agent,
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
                Ok(Message::Text(text)) => agent.sent(bridge, text.as_str()),
                Ok(Message::Binary(bytes)) => {
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    agent.sent(bridge, text);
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
            fd: wake.reader.as_raw_fd(),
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

/// A socket pair the hub signals when it queued a message: a byte waits on
/// `reader` until the connection's thread reads what's queued. A socket pair
/// rather than an eventfd, which macOS has none of.
struct Wake {
    reader: UnixStream,
    writer: UnixStream,
}

impl Wake {
    fn new() -> io::Result<Self> {
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        writer.set_nonblocking(true)?;
        Ok(Self { reader, writer })
    }

    /// A full buffer already holds a wake, so a write that would block
    /// isn't needed.
    fn wake(&self) {
        let _ = (&self.writer).write(&[1]);
    }

    fn clear(&self) {
        let mut drained = [0u8; 64];
        while matches!((&self.reader).read(&mut drained), Ok(read) if read > 0) {}
    }
}
