//! Codex's existing shared daemon speaks WebSocket text messages over its Unix socket.
use super::*;
use crate::agent::observe::socket::connect;
#[cfg(test)]
use std::os::unix::fs::MetadataExt;
use std::{io, path::Path};
use tungstenite::{
    Error as WsError, HandshakeError, Message,
    client::client_with_config,
    protocol::{
        WebSocketConfig,
        frame::{FrameHeader, coding::OpCode},
    },
};

// Limit work per actor iteration even if a peer continuously supplies fragments.
struct Stream {
    socket: UnixStream,
    budget: usize,
    progress: ReadProgress,
}
impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let limit = bytes.len().min(self.budget);
        if limit == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let count = self.socket.read(&mut bytes[..limit])?;
        self.budget -= count;
        self.progress.receive(&bytes[..count])?;
        Ok(count)
    }
}
impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.socket.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

// Tungstenite may read ahead into a partial next frame. Track only boundaries
// using its header parser (never payloads), so a complete message or interleaved
// ping cannot hide a stalled fragmented message inside the library's buffer.
#[derive(Default)]
struct ReadProgress {
    http_end: u32,
    upgraded: bool,
    header: [u8; 14],
    header_len: usize,
    remaining: u64,
    final_data: bool,
    frame_started: Option<Instant>,
    message_started: Option<Instant>,
}
impl ReadProgress {
    fn receive(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            if !self.upgraded {
                self.http_end = (self.http_end << 8) | u32::from(bytes[0]);
                self.upgraded = self.http_end == 0x0d0a0d0a;
                bytes = &bytes[1..];
                continue;
            }
            if self.remaining != 0 {
                let count = self.remaining.min(bytes.len() as u64) as usize;
                self.remaining -= count as u64;
                bytes = &bytes[count..];
                if self.remaining == 0 {
                    self.complete_frame();
                }
                continue;
            }
            self.frame_started.get_or_insert_with(Instant::now);
            if self.header_len == self.header.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Oversized WebSocket header",
                ));
            }
            self.header[self.header_len] = bytes[0];
            self.header_len += 1;
            bytes = &bytes[1..];
            let mut cursor = io::Cursor::new(&self.header[..self.header_len]);
            if let Some((header, length)) = FrameHeader::parse(&mut cursor)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?
            {
                if length > READ_LIMIT as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "WebSocket frame exceeds 128 MiB",
                    ));
                }
                let data = matches!(header.opcode, OpCode::Data(_));
                if data && self.message_started.is_none() {
                    self.message_started = self.frame_started;
                }
                self.final_data = data && header.is_final;
                self.header_len = 0;
                self.remaining = length;
                if length == 0 {
                    self.complete_frame();
                }
            }
        }
        Ok(())
    }
    fn complete_frame(&mut self) {
        self.frame_started = None;
        if self.final_data {
            self.message_started = None;
        }
    }
    fn partial_started(&self) -> Option<Instant> {
        self.message_started.or(self.frame_started)
    }
}

fn would_block(error: &WsError) -> bool {
    matches!(error, WsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock)
}

fn poll(
    socket: &UnixStream,
    wake: &mut UnixStream,
    command_stops: std::os::fd::RawFd,
    write: bool,
    timeout: i32,
) -> Result<bool, String> {
    let mut fds = [
        libc::pollfd {
            fd: socket.as_raw_fd(),
            events: if write { libc::POLLOUT } else { libc::POLLIN },
            revents: 0,
        },
        libc::pollfd {
            fd: wake.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: command_stops,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.to_string());
        }
    }
    if fds[1].revents != 0 {
        let mut bytes = [0; 256];
        while wake.read(&mut bytes).is_ok_and(|n| n != 0) {}
    }
    Ok(fds[2].revents != 0)
}

/// How long a launched server may spend bringing itself up before it accepts
/// at its own endpoint. Codex 0.169 binds about 0.1 s after exec with an empty
/// home and about 1 s against multi-gigabyte production state, so this leaves
/// more than ten times the slow case for a busy machine.
const LISTENER_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a launched server may additionally wait blocked on a file lock
/// another process holds. Codex serializes every app-server startup on one
/// `CODEX_HOME` behind a blocking lock it keeps for about a second each with
/// production state, so restarting many conversations after an update, or
/// any other Codex starting at the same time, queues later servers through no
/// fault of their own. A minute admits dozens of such startups ahead of this
/// one, yet still ends a wait on a holder that never lets go.
const LOCK_QUEUE_LIMIT: Duration = Duration::from_secs(60);

/// How often the launched server's lock waits are sampled. Each sample reads
/// `/proc/locks`, and a coarser estimate only shifts either limit by this much.
const LOCK_SAMPLE: Duration = Duration::from_millis(250);

/// The bounds [`join_launched`] holds a launched server to.
#[derive(Clone, Copy)]
struct ListenerLimits {
    own: Duration,
    queued: Duration,
    sample: Duration,
}

const LISTENER_LIMITS: ListenerLimits = ListenerLimits {
    own: LISTENER_TIMEOUT,
    queued: LOCK_QUEUE_LIMIT,
    sample: LOCK_SAMPLE,
};

/// A process of the launched server blocked waiting for a file lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    target_os = "macos",
    allow(
        dead_code,
        reason = "Darwin never observes a lock wait; see `launched_lock_wait`"
    )
)]
struct LockWait {
    /// The process holding the lock, when the kernel reports one.
    holder: Option<i32>,
}

/// Find a process of `group` that `locks`, in the format of `/proc/locks`,
/// shows blocked behind another lock. Each blocked request follows the lock
/// blocking it, marked `->`.
#[cfg(target_os = "linux")]
fn lock_wait_in(locks: &str, mut in_group: impl FnMut(i32) -> bool) -> Option<LockWait> {
    let mut holder = None;
    for line in locks.lines() {
        let mut fields = line.split_whitespace().skip(1).peekable();
        let blocked = fields.next_if_eq(&"->").is_some();
        let pid = fields.nth(3).and_then(|pid| pid.parse::<i32>().ok());
        if !blocked {
            holder = pid.filter(|pid| *pid > 0);
        } else if pid.is_some_and(&mut in_group) {
            return Some(LockWait { holder });
        }
    }
    None
}

/// Whether a process of the launched server whose process group is `group`
/// is blocked on a file lock another process holds.
#[cfg(target_os = "linux")]
fn launched_lock_wait(group: i32) -> Option<LockWait> {
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    lock_wait_in(&locks, |pid| {
        std::fs::read(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| crate::model::agent_recovery::process_identity(&stat))
            .is_some_and(|(actual, _)| actual == group)
    })
}

/// Darwin publishes no table of lock requests, so a process blocked on a
/// file lock cannot be told from one doing its own work: neither the
/// recorded lock owner nor `holds_open` on the lock file says who is waiting.
/// No wait is ever proved, so the server's whole startup is charged to its
/// own limit. That fails closed, never letting an unproved wait extend it,
/// but a server queued behind many other Codex startups on one `CODEX_HOME`
/// can run out of time where Linux would have waited for it.
#[cfg(target_os = "macos")]
fn launched_lock_wait(_group: i32) -> Option<LockWait> {
    None
}

/// Join the endpoint of a server this conversation launched, once it accepts.
///
/// The socket exists from the moment the server binds it, which is before it
/// listens, so a refusal there is a launch still in progress rather than a
/// failure. `halted` reports why waiting any longer is pointless.
///
/// Time the server spends blocked behind another process's file lock is
/// queueing rather than its own startup: `lock_wait` reports it, and it is
/// charged to `limits.queued` instead of `limits.own` and published in
/// `queued` for callers that bound the whole startup.
fn join_launched(
    path: &Path,
    limits: ListenerLimits,
    queued: &AtomicU64,
    upgrade_budget: Option<&UpgradeRestoreQueueBudget>,
    lock_wait: impl FnMut() -> Option<LockWait>,
    halted: impl FnMut() -> Option<&'static str>,
) -> Result<UnixStream, String> {
    join_launched_with_clock(
        path,
        limits,
        queued,
        upgrade_budget,
        lock_wait,
        halted,
        Instant::now,
        || thread::sleep(Duration::from_millis(20)),
    )
}

fn join_launched_with_clock(
    path: &Path,
    limits: ListenerLimits,
    queued: &AtomicU64,
    upgrade_budget: Option<&UpgradeRestoreQueueBudget>,
    mut lock_wait: impl FnMut() -> Option<LockWait>,
    mut halted: impl FnMut() -> Option<&'static str>,
    mut now: impl FnMut() -> Instant,
    mut pause: impl FnMut(),
) -> Result<UnixStream, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let started = now();
    let mut sampled = started;
    let mut waited = Duration::ZERO;
    loop {
        if let Ok(metadata) = std::fs::metadata(path)
            && metadata.file_type().is_socket()
        {
            match connect(path, metadata.dev(), metadata.ino()) {
                Ok(socket) => return Ok(socket),
                Err(error) if error.not_listening => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(reason) = halted() {
            return Err(reason.into());
        }
        let current = now();
        if current.duration_since(sampled) >= limits.sample {
            if let Some(wait) = lock_wait() {
                let sample = current.duration_since(sampled);
                waited += sample;
                queued.store(
                    u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                    Ordering::Release,
                );
                if upgrade_budget.is_some_and(|budget| budget.exhausted_after(sample)) {
                    return Err(
                        "Codex startup lock queue budget for this upgrade restore was exhausted"
                            .into(),
                    );
                }
                if waited >= limits.queued {
                    return Err(format!(
                        "Codex server waited more than {} seconds for {} to release a lock it needs to start",
                        limits.queued.as_secs(),
                        wait.holder.map_or_else(
                            || "another process".to_owned(),
                            |pid| format!("process {pid}")
                        ),
                    ));
                }
            }
            sampled = current;
        }
        if current.duration_since(started).saturating_sub(waited) >= limits.own {
            return Err(format!(
                "Codex server did not open its local socket within {} seconds",
                limits.own.as_secs()
            ));
        }
        pause();
    }
}

/// What a reader needs of a connection that failed, before what it failed with.
fn connection_lost(detail: impl std::fmt::Display) -> String {
    format!("{}\n{detail}", crate::chat::failure::CONNECTION_LOST)
}

fn startup_halt_reason(child: Option<&ChildGuard>, cancelled: bool) -> Option<&'static str> {
    if cancelled {
        return Some("Provider startup cancelled");
    }
    match child.map(ChildGuard::observed_exit_status) {
        Some(Ok(Some(_))) => Some("Codex server exited before opening its local socket"),
        Some(Err(_)) => Some("Cannot verify Codex server process identity during startup"),
        Some(Ok(None)) | None => None,
    }
}

impl Actor {
    /// Serve the listener this conversation's own server is bringing up.
    pub(super) fn run_launched_websocket(
        &mut self,
        initial: Step,
        path: &Path,
    ) -> Result<(), String> {
        // The provider leads its own process group whether this actor or a
        // native holder launched it.
        let (group, held) = match (&self.child, &self.native_holder) {
            (Some(child), _) => (Some(child.child.id() as i32), None),
            (None, Some(holder)) => (Some(holder.server().pid), Some(holder.server().clone())),
            (None, None) => (None, None),
        };
        let socket = join_launched(
            path,
            LISTENER_LIMITS,
            &self.startup_lock_wait,
            self.upgrade_queue_budget.as_ref(),
            || group.and_then(launched_lock_wait),
            || {
                startup_halt_reason(self.child.as_ref(), self.stop.load(Ordering::Acquire)).or_else(
                    || {
                        held.as_ref()
                            .is_some_and(crate::daemon::holder_registry::Process::exited)
                            .then_some("Codex server exited before opening its local socket")
                    },
                )
            },
        )?;
        self.serve_websocket(initial, socket)
    }

    pub(super) fn run_websocket(
        &mut self,
        initial: Step,
        path: &Path,
        device: u64,
        inode: u64,
    ) -> Result<(), String> {
        #[cfg(test)]
        tests::age(path, &mut self.started);
        let socket = connect(path, device, inode)?;
        self.serve_websocket(initial, socket)
    }

    fn serve_websocket(&mut self, initial: Step, socket: UnixStream) -> Result<(), String> {
        let pid = crate::pinned_process::peer_credentials(&socket)
            .ok()
            .and_then(|credentials| i32::try_from(credentials.pid).ok());
        if self.native_holder.is_some() {
            // The peer is only a candidate: an adopted server must match the
            // identity its holder recorded, and the holder proves a new one
            // descends from it before confirming it.
            let pid = pid.ok_or("Cannot verify owned app-server peer")?;
            let peer = crate::daemon::holder_registry::Process::read(pid)
                .map_err(|error| error.to_string())?;
            if self
                .expected_native_peer
                .as_ref()
                .is_some_and(|expected| expected != &peer)
            {
                return Err(
                    "Retained Codex endpoint belongs to a different app-server process".into(),
                );
            }
            #[cfg(target_os = "linux")]
            if let Some(holder) = self.native_holder.as_mut() {
                holder.observe_server(peer.clone());
            }
            self.request_ids.follow(&peer);
            self.native_peer = Some(peer);
        } else if let Some(peer) =
            pid.and_then(|pid| crate::daemon::holder_registry::Process::read(pid).ok())
        {
            self.request_ids.follow(&peer);
        }
        let config = WebSocketConfig::default()
            .read_buffer_size(8192)
            .write_buffer_size(0)
            .max_write_buffer_size(FRAME_LIMIT + 1024)
            .max_message_size(Some(READ_LIMIT))
            .max_frame_size(Some(READ_LIMIT));
        let stream = Stream {
            socket,
            budget: 64 * 1024,
            progress: ReadProgress::default(),
        };
        // Not `self.started`: waiting for the server to start can use up most of
        // that before there is anything to shake hands with.
        let connected = Instant::now();
        let mut handshake = client_with_config("ws://localhost/", stream, Some(config));
        let mut socket = loop {
            match handshake {
                Ok((socket, _)) => break socket,
                Err(HandshakeError::Failure(error)) => {
                    return Err(connection_lost(format!(
                        "Codex WebSocket handshake: {error}"
                    )));
                }
                Err(HandshakeError::Interrupted(mut pending)) => {
                    if self.stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    if connected.elapsed() > IO_TIMEOUT {
                        return Err(connection_lost(
                            "Codex WebSocket handshake timed out after 30 seconds",
                        ));
                    }
                    // A short bounded wait also handles interrupted writes without
                    // polling a writable socket in a busy loop while awaiting HTTP.
                    let stream = pending.get_mut().get_mut();
                    poll(&stream.socket, &mut self.wake, -1, false, 50)?;
                    stream.budget = 64 * 1024;
                    handshake = pending.handshake();
                }
            }
        };
        self.step(initial)?;
        let startup_started = Instant::now();
        let mut startup_progress = None;
        let mut flushing = false;
        let mut flushing_acks: Vec<FlushedCommand> = Vec::new();
        let mut closing = None;
        let mut close_sent = false;
        let mut peer_closed = false;
        let mut interrupt_sent = false;
        let mut interrupt_error = String::new();
        loop {
            if self.stop.load(Ordering::Acquire)
                && self
                    .native_holder
                    .as_ref()
                    .is_some_and(|holder| holder.is_durable())
                && (self.preserve_native.load(Ordering::Acquire)
                    || !self.native_installed.load(Ordering::Acquire))
            {
                // A proved owner keeps the server and current turn. Closing
                // this connection must not send an interrupt or flush an
                // uncertain queued prompt/approval during daemon replacement.
                return Ok(());
            }
            if self.stop.load(Ordering::Acquire) && closing.is_none() {
                closing = Some(Instant::now());
            }
            // Our close frame goes out only once nothing runs. A turn that starts
            // after it can't be interrupted here any more, and the peer hanging
            // up then loses nothing that closing waited for.
            let busy = !close_sent
                && self.state.lock().unwrap_or_else(|p| p.into_inner()).busy
                && !(interrupt_sent && self.only_a_later_turn_runs());
            if closing.is_some()
                && !close_sent
                && !peer_closed
                && self.pending.is_empty()
                && !flushing
                // Another turn can start as the interrupted one ends, and
                // needs its own interrupt.
                && busy
                && (!interrupt_sent || self.adapter.unstopped_turn_runs())
            {
                match self.begin_close_interrupt() {
                    Ok(step) => {
                        self.step(step)?;
                        interrupt_sent = true;
                    }
                    Err(error) => interrupt_error = error,
                }
            }
            if closing.is_some_and(|at: Instant| at.elapsed() > crate::chat::INTERRUPT_TIMEOUT) {
                return Err(format!(
                    "Codex didn't confirm that it stopped within 30 seconds, so it may still be working. Check what it did before you continue.{}",
                    if interrupt_error.is_empty() {
                        String::new()
                    } else {
                        format!(" ({interrupt_error})")
                    }
                ));
            }
            let mut idle_close_granted = false;
            if !flushing && !close_sent && !peer_closed {
                idle_close_granted = self.drain_commands(closing.is_some())?;
                if let Some(super::QueuedWrite {
                    bytes, on_flush, ..
                }) = self.pending.pop_front()
                {
                    self.queued -= bytes.len();
                    let text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
                    // WouldBlock means tungstenite has accepted and buffered this
                    // frame. Never send it again; flush before accepting another.
                    match socket.write(Message::Text(text.into())) {
                        Ok(()) => {}
                        Err(error) if would_block(&error) => {}
                        Err(error) => {
                            drop(on_flush);
                            self.fail_pending_acks();
                            self.read_remaining(&mut socket);
                            return Err(connection_lost(format!("Codex WebSocket write: {error}")));
                        }
                    }
                    flushing_acks.extend(on_flush);
                    flushing = true;
                }
            }
            if flushing {
                match socket.flush() {
                    Ok(()) => {
                        flushing = false;
                        self.write_started = if self.pending.is_empty() {
                            None
                        } else {
                            Some(Instant::now())
                        };
                        if !flushing_acks.is_empty() {
                            let flushed = std::mem::take(&mut flushing_acks);
                            self.complete_flushed(flushed);
                        }
                    }
                    Err(WsError::ConnectionClosed) => {
                        return self.websocket_closed(busy || !flushing_acks.is_empty());
                    }
                    Err(error) if would_block(&error) => {}
                    Err(error) => {
                        flushing_acks.clear();
                        self.fail_pending_acks();
                        self.read_remaining(&mut socket);
                        return Err(connection_lost(format!("Codex WebSocket flush: {error}")));
                    }
                }
            }
            let stream = socket.get_mut();
            stream.budget = 64 * 1024;
            let mut read_again = false;
            // Keep adapter ordering: all requests from one Step are sent before
            // processing the next application message. Control replies are
            // driven by tungstenite and share the bounded flush deadline.
            if self.pending.is_empty() && !flushing {
                match socket.read() {
                    Ok(Message::Text(text)) => {
                        self.first_frame = true;
                        let frame = serde_json::from_str(&text).map_err(|error| {
                            format!("Codex WebSocket text is not JSON: {error}")
                        })?;
                        let mut step = self.adapter.receive(frame)?;
                        if close_sent || peer_closed {
                            // An in-flight reply may request another catalog
                            // or history page. After Close no application
                            // writes can be sent: queuing one would also block
                            // reading the close acknowledgement. Keep its
                            // final events, but admit no further requests.
                            step.writes.clear();
                        }
                        self.provider_step(step)?;
                        startup_progress = Some(Instant::now());
                        read_again = true;
                    }
                    Ok(Message::Ping(_)) => {
                        flushing = true;
                        self.write_started.get_or_insert_with(Instant::now);
                        read_again = true;
                    }
                    Ok(Message::Pong(_)) => {
                        read_again = true;
                    }
                    Ok(Message::Close(_)) => {
                        peer_closed = true;
                        closing.get_or_insert_with(Instant::now);
                        flushing = true;
                        self.write_started.get_or_insert_with(Instant::now);
                        read_again = true;
                    }
                    Ok(_) => {
                        return Err("Codex WebSocket sent a non-text application message".into());
                    }
                    Err(WsError::ConnectionClosed) => return self.websocket_closed(busy),
                    Err(WsError::Protocol(
                        tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                    )) if close_sent => {
                        // Codex's shared server drops the socket after our
                        // close frame instead of echoing it. Work was already
                        // confirmed idle and our queue flushed; EOF completes
                        // detachment, not an unconfirmed interruption.
                        return self.websocket_closed(busy);
                    }
                    // The same, when it left something of ours unread.
                    Err(WsError::Io(error))
                        if close_sent && error.kind() == io::ErrorKind::ConnectionReset =>
                    {
                        return self.websocket_closed(busy);
                    }
                    Err(error) if would_block(&error) => {
                        read_again = socket.get_ref().budget == 0;
                        // Close only once all that has arrived is read: it can
                        // hold the start of another turn, which a server that
                        // outlives this connection would go on with.
                        if closing.is_some() && !close_sent && !peer_closed && !busy && !read_again
                        {
                            match socket.close(None) {
                                Ok(()) => {}
                                Err(error) if would_block(&error) => {}
                                Err(error) => {
                                    return Err(connection_lost(format!(
                                        "Codex WebSocket close: {error}"
                                    )));
                                }
                            }
                            close_sent = true;
                            flushing = true;
                            self.write_started.get_or_insert_with(Instant::now);
                        }
                    }
                    Err(error) => {
                        return Err(connection_lost(format!("Codex WebSocket read: {error}")));
                    }
                }
            }
            let partial_started = socket.get_ref().progress.partial_started();
            if partial_started.is_some_and(|at| at.elapsed() > IO_TIMEOUT) {
                return Err(connection_lost(
                    "Codex WebSocket message remained incomplete for 30 seconds",
                ));
            }
            let initializing = !self.first_frame || self.adapter.initialization_pending();
            if closing.is_none()
                && initializing
                && self
                    .startup
                    .expired(startup_started, startup_progress, Instant::now())
            {
                return Err(if self.first_frame {
                    "Provider initialization timed out before the provider reported it was ready"
                        .into()
                } else {
                    "Provider initialization timed out without a JSON protocol frame".into()
                });
            }
            if self
                .write_started
                .is_some_and(|at| at.elapsed() > IO_TIMEOUT)
            {
                return Err(connection_lost(
                    "Codex WebSocket write stalled for 30 seconds",
                ));
            }
            // An answer already received settles its outcome first.
            let settles = !close_sent && !peer_closed && !flushing;
            if settles && !read_again {
                let now = Instant::now();
                self.expire_task_stops(now);
                while let Some(step) = self.adapter.expire_outcome(now) {
                    self.provider_step(step)?;
                }
            }
            self.retry_receipts();
            if self.dirty
                && self.visible.load(Ordering::Acquire)
                && self.last_present.elapsed() >= PRESENT_INTERVAL
            {
                self.dirty = false;
                self.last_present = Instant::now();
                (self.notify)(super::Update::Presentation);
            }
            if idle_close_granted {
                continue;
            }
            let timeout = if read_again
                || (!flushing && (!self.pending.is_empty() || !self.incoming.is_empty()))
            {
                0
            } else if self.dirty && self.visible.load(Ordering::Acquire) {
                50
            } else if initializing
                || partial_started.is_some()
                || self.write_started.is_some()
                || closing.is_some()
            {
                250
            } else {
                -1
            };
            let now = Instant::now();
            let timeout = self.receipt_retries.poll_timeout(timeout, now);
            let deadline = [self.adapter.outcome_deadline(), self.task_stop_deadline()]
                .into_iter()
                .flatten()
                .min()
                .filter(|_| settles);
            let timeout = Self::poll_timeout_at(timeout, deadline, now);
            let command_stops = self
                .native_holder
                .as_ref()
                .map_or(-1, Holder::command_stop_fd);
            if poll(
                &socket.get_ref().socket,
                &mut self.wake,
                command_stops,
                flushing,
                timeout,
            )? && let Some(holder) = &mut self.native_holder
            {
                let stops = holder.take_command_stops();
                self.publish_command_stops(&stops);
            }
        }
    }

    /// Reads what the server had sent before it ended and broke a write to it.
    fn read_remaining(&mut self, socket: &mut tungstenite::WebSocket<Stream>) {
        loop {
            socket.get_mut().budget = 64 * 1024;
            let text = match socket.read() {
                Ok(Message::Text(text)) => text,
                Ok(_) => continue,
                // Only this read's share of a longer message was used up.
                Err(error) if would_block(&error) && socket.get_ref().budget == 0 => continue,
                Err(_) => return,
            };
            let step = serde_json::from_str(&text)
                .map_err(|error| error.to_string())
                .and_then(|frame| self.adapter.receive(frame));
            let Ok(mut step) = step else { return };
            step.writes.clear();
            if self.provider_step(step).is_err() {
                return;
            }
        }
    }

    fn websocket_closed(&self, busy: bool) -> Result<(), String> {
        let asked = self.stop.load(Ordering::Acquire);
        // A subagent, a question or a message still unanswered is work too.
        let unsettled = || {
            !self.first_frame
                || self.adapter.initialization_pending()
                || self.adapter.compaction_admission_pending()
                || self
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .holds_work()
        };
        if busy || !self.pending.is_empty() || (!asked && unsettled()) {
            Err(connection_lost(
                "Codex closed the connection before pending work was confirmed",
            ))
        } else if !asked && (self.child.is_some() || self.native_holder.is_some()) {
            // Whatever its reason, this chat's own server is done with it. One
            // that still runs is ended, as nothing else reads it. A shared
            // server may let a reader go.
            if self.native_installed.load(Ordering::Acquire) {
                self.detached_work.hung_up();
                self.release_native.store(true, Ordering::Release);
            }
            Err("Codex closed its connection to this chat".into())
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Endpoints whose actors count as having waited long to connect.
    static AGED: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn age(path: &Path, started: &mut Instant) {
        if AGED.lock().unwrap().iter().any(|aged| aged == path) {
            *started = started.checked_sub(IO_TIMEOUT * 2).unwrap();
        }
    }

    /// Join without lock waits, under the production limits.
    fn join(
        path: &Path,
        halted: impl FnMut() -> Option<&'static str>,
    ) -> Result<UnixStream, String> {
        join_launched(
            path,
            LISTENER_LIMITS,
            &AtomicU64::new(0),
            None,
            || None,
            halted,
        )
    }

    /// The wait for a server to start is timed on its own, and must not leave
    /// its handshake without any time.
    #[test]
    fn a_server_that_was_long_in_starting_still_gets_its_handshake() {
        struct Idle;
        impl Adapter for Idle {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                })
            }

            fn command(&mut self, _: Command) -> Result<Step, String> {
                Ok(Step::default())
            }

            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("slow-start.sock");
        AGED.lock().unwrap().push(path.clone());
        let listener = crate::descriptor::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let (connected, handshake) = crossbeam_channel::bounded(1);
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            // The client must find no answer yet when it first looks.
            thread::sleep(Duration::from_millis(100));
            let accepted = tungstenite::accept(stream);
            connected.send(accepted.is_ok()).unwrap();
            if let Ok(mut socket) = accepted {
                while socket.read().is_ok() {}
            }
        });
        let spec = ProcessSpec {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::UnixWebSocket {
                socket: path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            program: "/nonexistent/slow-start-fixture".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(Idle);
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        // Without time left, the client is gone before the server answers,
        // which the answer itself may still not notice.
        assert!(handshake.recv_timeout(Duration::from_secs(5)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot(None).unwrap().ready {
            assert_eq!(handle.failure(), None);
            assert!(Instant::now() < deadline, "the chat never became ready");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(handle.failure(), None);
        handle.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn in_flight_response_after_close_keeps_final_events_without_queuing_new_requests() {
        use serde_json::{Value, json};

        struct LateResponse {
            ready: crossbeam_channel::Sender<()>,
        }
        impl Adapter for LateResponse {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    writes: vec![json!({"method":"initialize"})],
                    ..Step::default()
                })
            }

            fn command(&mut self, _: Command) -> Result<Step, String> {
                Err("fixture does not accept provider commands".into())
            }

            fn receive(&mut self, frame: Value) -> Result<Step, String> {
                if frame["ready"] == true {
                    self.ready.send(()).unwrap();
                    return Ok(Step {
                        events: vec![Event::Ready(true)],
                        ..Step::default()
                    });
                }
                assert_eq!(frame, json!({"late":true}));
                // Catalog/history replies can finish setup or start a next
                // page even after the transport has sent its Close frame.
                Ok(Step {
                    writes: vec![json!({"method":"follow-up"})],
                    events: vec![Event::Session {
                        id: "retained-thread".into(),
                        title: Some("Final provider title".into()),
                    }],
                    ..Step::default()
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("late-response.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            assert!(matches!(socket.read().unwrap(), Message::Text(_)));
            // More than may be written to a provider, as a page of history with
            // many pictures is.
            let page = json!({"ready":true, "page":"x".repeat(FRAME_LIMIT)});
            socket.send(Message::Text(page.to_string().into())).unwrap();
            assert!(matches!(socket.read().unwrap(), Message::Close(_)));
            // Model an application reply already in flight when the client
            // closes. Write its server frame directly because tungstenite's
            // server API forbids starting Text after observing the Close.
            let response = br#"{"late":true}"#;
            let mut frames = vec![0x81, response.len() as u8];
            frames.extend_from_slice(response);
            frames.extend_from_slice(&[0x88, 0]);
            socket.get_mut().write_all(&frames).unwrap();
        });
        let spec = ProcessSpec {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::UnixWebSocket {
                socket: path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            program: "/nonexistent/late-response-fixture".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let (ready, initialized) = crossbeam_channel::bounded(1);
        let mut adapter: Box<dyn Adapter> = Box::new(LateResponse { ready });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        initialized.recv_timeout(Duration::from_secs(30)).unwrap();
        let (closed, settled) = crossbeam_channel::bounded(1);
        let closing = handle.clone();
        let closer = thread::spawn(move || closed.send(closing.close()).unwrap());
        let timely = settled.recv_timeout(Duration::from_secs(5));
        // Join even on failure: the old pending-write deadlock times out in
        // its own close bound, and must not leak a worker into another test.
        closer.join().unwrap();
        server.join().unwrap();
        timely
            .expect("a late response wedged the WebSocket close handshake")
            .unwrap();
        assert_eq!(handle.failure(), None);
        assert!(!handle.owns_work());
        assert_eq!(
            handle.snapshot(None).unwrap().title.as_deref(),
            Some("Final provider title"),
            "closing must retain semantic events from the in-flight response"
        );
    }

    /// The server says nothing more, so only the deadline can wake the chat.
    #[test]
    fn an_outcome_the_server_never_settles_expires() {
        use serde_json::{Value, json};

        struct Unanswered(Option<Instant>);
        impl Adapter for Unanswered {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    writes: vec![json!({"method":"initialize"})],
                    ..Step::default()
                })
            }

            fn command(&mut self, _: Command) -> Result<Step, String> {
                Err("fixture does not accept provider commands".into())
            }

            fn receive(&mut self, _: Value) -> Result<Step, String> {
                self.0 = Some(Instant::now() + Duration::from_millis(50));
                Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                })
            }

            fn outcome_deadline(&self) -> Option<Instant> {
                self.0
            }

            fn expire_outcome(&mut self, now: Instant) -> Option<Step> {
                self.0.take_if(|deadline| *deadline <= now)?;
                Some(Step {
                    writes: vec![json!({"method":"expired"})],
                    ..Step::default()
                })
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("unanswered.sock");
        let listener = crate::descriptor::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let (expired, told) = crossbeam_channel::bounded(1);
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            assert!(matches!(socket.read().unwrap(), Message::Text(_)));
            socket.send(Message::Text("{}".into())).unwrap();
            let sent = socket.read();
            expired
                .send(matches!(&sent, Ok(Message::Text(text)) if text.contains("expired")))
                .unwrap();
            // Until the chat closes, answering its close.
            while socket.read().is_ok() {}
        });
        let spec = ProcessSpec {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::UnixWebSocket {
                socket: path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            program: "/nonexistent/unanswered-fixture".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(Unanswered(None));
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        let expired = told.recv_timeout(Duration::from_secs(30));
        let closed = handle.close();
        server.join().unwrap();
        assert_eq!(expired, Ok(true));
        closed.unwrap();
    }

    /// A page of a conversation full of screenshots is one large message.
    #[test]
    fn a_message_may_be_larger_than_a_request_but_not_boundless() {
        for (length, fits) in [
            (FRAME_LIMIT + 1, true),
            (READ_LIMIT, true),
            (READ_LIMIT + 1, false),
        ] {
            let mut progress = ReadProgress {
                upgraded: true,
                ..ReadProgress::default()
            };
            let mut header = vec![0x81, 127];
            header.extend_from_slice(&(length as u64).to_be_bytes());
            assert_eq!(progress.receive(&header).is_ok(), fits, "{length}");
            let mut line = Vec::new();
            // With the newline that ends it.
            assert_eq!(
                reserve_frame(&mut line, length + 1).is_ok(),
                fits,
                "{length}"
            );
        }
    }

    #[test]
    fn partial_message_deadline_survives_read_ahead_and_interleaved_ping() {
        let mut progress = ReadProgress::default();
        progress
            .receive(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .unwrap();
        // Complete text, fragmented text start, and ping in one socket read.
        progress
            .receive(&[0x81, 1, b'x', 0x01, 1, b'a', 0x89, 1, b'p'])
            .unwrap();
        let started = progress.partial_started().unwrap();
        // An incomplete final continuation must keep the original deadline.
        progress.receive(&[0x80, 2, b'b']).unwrap();
        assert_eq!(progress.partial_started(), Some(started));
        progress.receive(b"c").unwrap();
        assert!(progress.partial_started().is_none());
        // A complete message must not conceal a read-ahead partial next header.
        progress.receive(&[0x81, 1, b'x', 0x81]).unwrap();
        assert!(progress.partial_started().is_some());
        progress.receive(&[0]).unwrap();
        assert!(progress.partial_started().is_none());
    }

    #[test]
    fn replaced_socket_is_not_joined() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        let original = crate::descriptor::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let replacement = crate::descriptor::bind(&path).unwrap();
        replacement.set_nonblocking(true).unwrap();
        assert!(connect(&path, metadata.dev(), metadata.ino()).is_err());
        assert_eq!(
            replacement.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(original);
    }

    /// A socket bound at `path` that accepts nothing until it is told to
    /// listen, which is how a starting server first leaves its endpoint.
    fn bound(path: &Path) -> std::os::fd::OwnedFd {
        let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        address.sun_family = libc::AF_UNIX as _;
        let bytes = path.as_os_str().as_encoded_bytes();
        assert!(bytes.len() < address.sun_path.len());
        for (target, byte) in address.sun_path.iter_mut().zip(bytes) {
            *target = *byte as _;
        }
        let socket = crate::descriptor::unix_socket(libc::SOCK_STREAM, false).unwrap();
        let result = unsafe {
            libc::bind(
                socket.as_raw_fd(),
                (&address as *const libc::sockaddr_un).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as _,
            )
        };
        assert_eq!(result, 0, "{}", io::Error::last_os_error());
        socket
    }

    #[test]
    fn a_launched_server_is_joined_once_it_starts_listening() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        let server = bound(&path);
        let metadata = std::fs::metadata(&path).unwrap();
        // Joining an endpoint nobody launched stays a single, final attempt.
        assert!(
            connect(&path, metadata.dev(), metadata.ino())
                .unwrap_err()
                .not_listening
        );
        let mut polls = 0;
        let joined = join(&path, || {
            polls += 1;
            if polls == 3 {
                assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 1) }, 0);
            }
            None
        });
        assert!(joined.is_ok(), "{joined:?}");
        assert_eq!(polls, 3);
    }

    #[test]
    fn launched_server_exit_observation_preserves_original_child_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.sock");
        let mut provider = ChildGuard::spawn(
            Process::new("/bin/sh")
                .args(["-c", "exit 7"])
                .process_group(0),
        );
        assert_eq!(
            join(&path, || startup_halt_reason(Some(&provider), false)).unwrap_err(),
            "Codex server exited before opening its local socket"
        );
        assert_eq!(
            provider.observed_exit_status().unwrap().unwrap().code(),
            Some(7)
        );
        provider.terminate().unwrap();
        assert_eq!(provider.child.try_wait().unwrap().unwrap().code(), Some(7));

        let mut provider = ChildGuard::spawn(Process::new("true").process_group(0));
        provider.child.wait().unwrap();
        assert_eq!(
            join(&path, || startup_halt_reason(Some(&provider), false)).unwrap_err(),
            "Cannot verify Codex server process identity during startup"
        );
        assert_eq!(
            provider.terminate().unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn waiting_for_a_launched_server_ends_when_it_cannot_arrive() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        assert_eq!(
            join(&path, || Some("Provider startup cancelled")).unwrap_err(),
            "Provider startup cancelled"
        );
        let _server = bound(&path);
        assert_eq!(
            join(&path, || Some(
                "Codex server exited before opening its local socket"
            ))
            .unwrap_err(),
            "Codex server exited before opening its local socket"
        );
    }

    // Darwin publishes no lock-request table, so no wait is ever observed.
    #[cfg(target_os = "linux")]
    #[test]
    fn lock_waits_are_found_only_for_the_launched_servers_group() {
        let locks = "\
1: FLOCK  ADVISORY  WRITE 400 00:1e:77 0 EOF
1: -> FLOCK  ADVISORY  WRITE 401 00:1e:77 0 EOF
1: -> FLOCK  ADVISORY  WRITE 402 00:1e:77 0 EOF
2: POSIX  ADVISORY  WRITE 500 00:1e:78 0 EOF
3: OFDLCK ADVISORY  WRITE -1 00:1e:79 0 EOF
3: -> OFDLCK ADVISORY  WRITE 403 00:1e:79 0 EOF
";
        // A blocked request names the lock printed above it.
        assert_eq!(
            lock_wait_in(locks, |pid| pid == 402),
            Some(LockWait { holder: Some(400) })
        );
        // An open file description lock has no owning process to name.
        assert_eq!(
            lock_wait_in(locks, |pid| pid == 403),
            Some(LockWait { holder: None })
        );
        // Holding a lock, or waiting outside the group, is not queueing.
        assert_eq!(lock_wait_in(locks, |pid| pid == 400 || pid == 500), None);
        assert_eq!(lock_wait_in("", |_| true), None);
    }

    // Darwin publishes no lock-request table, so no wait is ever observed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_launched_server_blocked_on_a_held_lock_is_observed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("startup.lock");
        let lock = std::fs::File::create(&path).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let lock_descriptor = lock.as_raw_fd();
        // As with Codex behind its launcher, a child of the group's leader
        // blocks, so the wait is attributed through the process group. Only
        // async-signal-safe calls run after fork.
        let leader = unsafe { libc::fork() };
        assert!(leader >= 0);
        if leader == 0 {
            unsafe {
                // flock follows the inherited open file description. Neither
                // child may retain the parent's lock while waiting for it.
                libc::close(lock_descriptor);
                libc::setpgid(0, 0);
                let blocked = libc::fork();
                if blocked == 0 {
                    let descriptor = libc::open(name.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
                    libc::_exit(i32::from(
                        descriptor < 0 || libc::flock(descriptor, libc::LOCK_EX) != 0,
                    ));
                }
                let mut status = 0;
                libc::waitpid(blocked, &mut status, 0);
                libc::_exit(i32::from(
                    blocked < 0 || !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0,
                ));
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let wait = loop {
            if let Some(wait) = launched_lock_wait(leader) {
                break wait;
            }
            assert!(Instant::now() < deadline, "the server never blocked");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(wait.holder, Some(std::process::id() as i32));
        assert_eq!(launched_lock_wait(i32::MAX), None);
        drop(lock);
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(leader, &mut status, 0) }, leader);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        assert_eq!(launched_lock_wait(leader), None);
    }

    #[test]
    fn time_queued_behind_another_lock_holder_is_not_charged_to_startup() {
        let directory = tempfile::tempdir().unwrap();
        let second = Duration::from_secs(1);
        let limits = ListenerLimits {
            own: 3 * second,
            queued: 50 * second,
            sample: second,
        };
        let attempt = |path: &Path, lock_until: Duration| {
            let queued = AtomicU64::new(0);
            let origin = Instant::now();
            let elapsed = std::cell::Cell::new(Duration::ZERO);
            let mut server = None;
            let joined = join_launched_with_clock(
                path,
                limits,
                &queued,
                None,
                || (elapsed.get() < lock_until).then_some(LockWait { holder: Some(7) }),
                || None,
                || origin + elapsed.get(),
                || {
                    elapsed.set(elapsed.get() + second);
                    if elapsed.get() == 10 * second {
                        let bound = bound(path);
                        assert_eq!(unsafe { libc::listen(bound.as_raw_fd(), 1) }, 0);
                        server = Some(bound);
                    }
                },
            );
            drop(server);
            (
                joined,
                elapsed.get(),
                Duration::from_millis(queued.load(Ordering::Acquire)),
            )
        };
        let (joined, elapsed, queued) = attempt(&directory.path().join("queued.sock"), 9 * second);
        assert!(joined.is_ok(), "{joined:?}");
        assert_eq!(elapsed, 10 * second);
        assert_eq!(queued, 8 * second);

        let (joined, elapsed, queued) =
            attempt(&directory.path().join("unqueued.sock"), Duration::ZERO);
        assert_eq!(
            joined.unwrap_err(),
            "Codex server did not open its local socket within 3 seconds",
        );
        assert_eq!(elapsed, limits.own);
        assert_eq!(queued, Duration::ZERO);
    }

    #[test]
    fn failed_unpublished_restart_leaves_only_its_unspent_lock_queue_budget() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        let budget = UpgradeRestoreQueueBudget::default();
        let second = Duration::from_secs(1);
        let limits = ListenerLimits {
            sample: second,
            ..LISTENER_LIMITS
        };
        let attempt = |stopped_at: Option<Duration>| {
            let origin = Instant::now();
            let elapsed = std::cell::Cell::new(Duration::ZERO);
            let queued = AtomicU64::new(0);
            let result = join_launched_with_clock(
                &path,
                limits,
                &queued,
                Some(&budget),
                || Some(LockWait { holder: None }),
                || {
                    (stopped_at == Some(elapsed.get()))
                        .then_some("The unpublished provider stopped")
                },
                || origin + elapsed.get(),
                || elapsed.set(elapsed.get() + second),
            );
            let queued = Duration::from_millis(queued.load(Ordering::Acquire));
            (result.unwrap_err(), queued)
        };

        assert_eq!(
            attempt(Some(41 * second)),
            ("The unpublished provider stopped".into(), 40 * second),
        );
        let exhausted = "Codex startup lock queue budget for this upgrade restore was exhausted";
        assert_eq!(attempt(None), (exhausted.into(), 20 * second));
        assert_eq!(attempt(None), (exhausted.into(), second));

        // Only a real lock wait needs aggregate capacity. A later listener
        // that starts without queueing may still be restored.
        let server = bound(&path);
        assert_eq!(unsafe { libc::listen(server.as_raw_fd(), 1) }, 0);
        assert!(
            join_launched(
                &path,
                limits,
                &AtomicU64::new(0),
                Some(&budget),
                || None,
                || None,
            )
            .is_ok()
        );
    }

    #[test]
    fn a_lock_that_is_never_released_ends_the_wait_naming_its_holder() {
        let directory = tempfile::tempdir().unwrap();
        let limits = ListenerLimits {
            own: Duration::from_secs(5),
            queued: Duration::from_millis(200),
            sample: Duration::from_millis(20),
        };
        let started = Instant::now();
        let error = join_launched(
            &directory.path().join("codex.sock"),
            limits,
            &AtomicU64::new(0),
            None,
            || Some(LockWait { holder: Some(4242) }),
            || None,
        )
        .unwrap_err();
        assert!(
            error.starts_with("Codex server waited more than")
                && error.ends_with("for process 4242 to release a lock it needs to start"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// An unanswered task stop on a WebSocket actor wakes its poll loop and
    /// fails as unacknowledged while the connection stays open.
    #[test]
    fn an_unanswered_task_stop_times_out_on_websocket() {
        use std::collections::BTreeMap;

        struct SilentStop;
        impl Adapter for SilentStop {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    events: vec![Event::Ready(true)],
                    ..Step::default()
                })
            }

            fn command(&mut self, _: Command) -> Result<Step, String> {
                Err("fixture does not accept provider commands".into())
            }

            fn stop_task(&mut self, item: &str) -> Result<Step, String> {
                Ok(Step {
                    prompt_acknowledgement: Some(PromptAcknowledgement::Pending(item.into())),
                    ..Step::default()
                })
            }

            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            if let Ok(mut socket) = tungstenite::accept(stream) {
                while socket.read().is_ok() {}
            }
        });
        let spec = ProcessSpec {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::UnixWebSocket {
                socket: path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            program: "/nonexistent/silent-stop-fixture".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let mut adapter: Box<dyn Adapter> = Box::new(SilentStop);
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot(None).unwrap().ready {
            assert_eq!(handle.failure(), None);
            assert!(Instant::now() < deadline, "the chat never became ready");
            thread::sleep(Duration::from_millis(5));
        }
        let reply = handle
            .enqueue_actor_command(ActorCommand::StopTask("server".into()))
            .unwrap();
        assert!(matches!(
            reply.recv_timeout(COMMAND_ACKNOWLEDGEMENT + Duration::from_secs(5)),
            Ok(Err(Rejection::Unacknowledged(_)))
        ));
        assert_eq!(handle.failure(), None);
        handle.close().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn websocket_close_stop_attributes_close_cause() {
        use crate::chat::{StopCause, stopped_notice};
        use std::collections::BTreeMap;

        type Kept = Arc<Mutex<Vec<(String, StopCause)>>>;
        struct BusyClose {
            kept: Kept,
        }
        impl Adapter for BusyClose {
            fn initialize(&mut self) -> Result<Step, String> {
                Ok(Step {
                    events: vec![
                        Event::Ready(true),
                        Event::TurnStarted,
                        Event::Status {
                            busy: true,
                            detail: "Working".into(),
                        },
                    ],
                    ..Step::default()
                })
            }

            fn command(&mut self, command: Command) -> Result<Step, String> {
                match command {
                    Command::Interrupt => Ok(Step {
                        events: vec![
                            Event::Item(stopped_notice("ws-close-stop".into())),
                            Event::Status {
                                busy: false,
                                detail: "Ready".into(),
                            },
                        ],
                        ..Step::default()
                    }),
                    other => Err(format!("unexpected command: {other:?}")),
                }
            }

            fn remember_stop(&mut self, marker: &str, by: &StopCause) {
                self.kept
                    .lock()
                    .unwrap()
                    .push((marker.to_owned(), by.clone()));
            }

            fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
                Ok(Step::default())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("codex-close-stop.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            if let Ok(mut socket) = tungstenite::accept(stream) {
                while socket.read().is_ok() {}
            }
        });
        let spec = ProcessSpec {
            execution: None,
            messages: None,
            stdout_noise: None,
            followed: false,
            transport: TransportSpec::UnixWebSocket {
                socket: path,
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            program: "/nonexistent/close-stop-fixture".into(),
            arguments: Vec::new(),
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let kept = Kept::default();
        let mut adapter: Box<dyn Adapter> = Box::new(BusyClose { kept: kept.clone() });
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let handle = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot(None).unwrap().busy {
            assert_eq!(handle.failure(), None);
            assert!(Instant::now() < deadline, "the chat never became busy");
            thread::sleep(Duration::from_millis(5));
        }
        let lead = StopCause::agent("lead");
        handle.decide_close_cause(lead.clone());
        handle.close().unwrap();
        assert_eq!(*kept.lock().unwrap(), [("ws-close-stop".into(), lead)]);
        server.join().unwrap();
    }
}
