//! Opens a control connection, pins the daemon proof, and hands the stream to the client.

use std::{
    collections::{BTreeSet, VecDeque},
    io::{self, Read},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use crate::{
    model::DaemonRun,
    terminal::ipc::{
        ClientEnvelope, ClientRequest, FrameError, MAX_FRAME_BYTES, OLDEST_PROTOCOL,
        PROTOCOL_VERSION, ProtocolErrorCode, ServerEnvelope, ServerMessage,
        capabilities::{Capabilities, Hello, read_answer},
        client_session::{
            DeadlineReader, DeadlineWriter, Greeting, HandshakeError, ReplyError, connect_until,
            validate_handshake,
        },
        encoding_for, write_frame,
    },
};

use super::{
    ControlClient, ControlError, Hangup, REMOTE_HANDSHAKE_TIMEOUT, io_timeout, message_name,
    reply_error,
};

impl ControlClient {
    /// Connect and complete a proof-pinning handshake with no expected proof.
    /// In a window whose daemon went away a moment ago, this waits for the one
    /// that takes its place.
    pub fn connect(socket_path: &Path) -> Result<Self, ControlError> {
        let connected = Self::connect_observing_socket(socket_path, |_| Ok(()));
        #[cfg(feature = "ui")]
        if connected
            .as_ref()
            .is_err_and(|error| error.is_daemon_changing() || super::is_timeout_error(error))
            && crate::daemon_health::outwait_absence(socket_path)
        {
            return Self::connect_observing_socket(socket_path, |_| Ok(()));
        }
        connected
    }

    /// Connect and complete the handshake by `deadline`, for a caller that
    /// gives up then, such as a provider's hook, rather than after the
    /// ordinary handshake budget.
    pub fn connect_before(socket_path: &Path, deadline: Instant) -> Result<Self, ControlError> {
        let stream =
            connect_until(socket_path, deadline, || false).map_err(ControlError::Connect)?;
        Self::from_stream_at(
            stream,
            deadline,
            deadline,
            HandshakePolicy::Correlated(PROTOCOL_VERSION),
            None::<fn() -> Instant>,
        )
    }

    /// [`Self::connect`] for an answer the caller may stop wanting:
    /// cancelling closes the connection, from before its handshake for as long
    /// as the waker is held.
    #[cfg(feature = "ui")]
    pub(crate) fn connect_unless<'token>(
        socket_path: &Path,
        cancel: &'token crate::process::CancellationToken,
    ) -> Result<(Self, crate::process::CancellationWaker<'token>), ControlError> {
        let health_request = crate::daemon_health::begin();
        let now = Instant::now();
        let deadline = now + Self::handshake_timeout(crate::device::is_bridge_socket(socket_path));
        let write_deadline = deadline.min(now + io_timeout());
        let result = (|| {
            let stream = connect_until(socket_path, write_deadline, || cancel.is_cancelled())
                .map_err(ControlError::Connect)?;
            let hang_up = cancel.hang_up(stream.try_clone().map_err(ControlError::Configure)?);
            let mut client = Self::from_stream_at(
                stream,
                deadline,
                write_deadline,
                HandshakePolicy::Correlated(PROTOCOL_VERSION),
                None::<fn() -> Instant>,
            )?;
            client.given_up = Some(cancel.clone());
            Ok((client, hang_up))
        })();
        if !cancel.is_cancelled() {
            crate::daemon_health::connection(socket_path, &result, health_request);
        }
        result
    }

    /// Read status from the current daemon or from protocols 266 and 267.
    /// A legacy connection is only used for the two read-only status requests.
    pub fn inspect_daemon(
        socket_path: &Path,
    ) -> Result<crate::terminal_ipc::DaemonStatus, ControlError> {
        let mut client = match Self::connect(socket_path) {
            Err(ControlError::UnsupportedVersion {
                actual: protocol @ (266 | 267),
            }) => Self::connect_with_policy(
                socket_path,
                |_| Ok(()),
                HandshakePolicy::Correlated(protocol),
            )?,
            result => result?,
        };
        client.daemon_status()
    }

    /// Read status and any shutdown-wait detail on one connection without
    /// sending any extra frame to a daemon that predates shutdown waiting.
    pub fn inspect_daemon_with_waiting(
        socket_path: &Path,
    ) -> Result<(crate::terminal_ipc::DaemonStatus, Option<String>), ControlError> {
        let mut client = match Self::connect(socket_path) {
            Err(ControlError::UnsupportedVersion {
                actual: protocol @ (266 | 267),
            }) => Self::connect_with_policy(
                socket_path,
                |_| Ok(()),
                HandshakePolicy::Correlated(protocol),
            )?,
            result => result?,
        };
        let status = client.daemon_status()?;
        let waiting = if matches!(
            status.shutdown,
            Some(
                crate::terminal_ipc::ShutdownState::Draining
                    | crate::terminal_ipc::ShutdownState::CleanupFailed { .. }
            )
        ) {
            client.daemon_shutdown_waiting().ok().flatten().flatten()
        } else {
            None
        };
        Ok((status, waiting))
    }

    /// Let a blocking observer hand its owner the cancellation handle before
    /// the daemon handshake starts. Report pre-handshake capacity refusals so
    /// the observer can wait for a slot on the same socket.
    pub fn connect_with_hangup(
        socket_path: &Path,
        connected: impl FnOnce(Hangup) -> io::Result<()>,
    ) -> Result<Self, ControlError> {
        Self::connect_with_policy(
            socket_path,
            |stream| connected(Hangup(stream.try_clone()?)),
            HandshakePolicy::ReportCapacity,
        )
    }

    /// Like [`Self::connect_with_hangup`], bounded by `deadline` across both
    /// socket connect (including SSH bridge startup) and daemon handshake.
    pub fn connect_with_hangup_before(
        socket_path: &Path,
        deadline: Instant,
        connected: impl FnOnce(Hangup) -> io::Result<()>,
    ) -> Result<Self, ControlError> {
        Self::connect_with_policy_at(
            socket_path,
            deadline,
            deadline,
            |stream| connected(Hangup(stream.try_clone()?)),
            HandshakePolicy::ReportCapacity,
        )
    }

    /// The stable identity reported by this connection's daemon, when supported.
    pub fn device_id(&self) -> Option<crate::device::DeviceId> {
        self.device_id
    }

    /// Make the socket available for cancellation before the handshake.
    #[doc(hidden)]
    pub fn connect_observing_socket(
        socket_path: &Path,
        connected: impl FnOnce(&UnixStream) -> io::Result<()>,
    ) -> Result<Self, ControlError> {
        Self::connect_with_policy(
            socket_path,
            connected,
            HandshakePolicy::Correlated(PROTOCOL_VERSION),
        )
    }

    fn connect_with_policy(
        socket_path: &Path,
        connected: impl FnOnce(&UnixStream) -> io::Result<()>,
        policy: HandshakePolicy,
    ) -> Result<Self, ControlError> {
        let now = Instant::now();
        let deadline = now + Self::handshake_timeout(crate::device::is_bridge_socket(socket_path));
        Self::connect_with_policy_at(
            socket_path,
            deadline,
            deadline.min(now + io_timeout()),
            connected,
            policy,
        )
    }

    fn connect_with_policy_at(
        socket_path: &Path,
        deadline: Instant,
        write_deadline: Instant,
        connected: impl FnOnce(&UnixStream) -> io::Result<()>,
        policy: HandshakePolicy,
    ) -> Result<Self, ControlError> {
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let result = (|| {
            let stream = connect_until(socket_path, write_deadline, || false)
                .map_err(ControlError::Connect)?;
            connected(&stream).map_err(ControlError::Configure)?;
            Self::from_stream_at(
                stream,
                deadline,
                write_deadline,
                policy,
                None::<fn() -> Instant>,
            )
        })();
        // A capacity close can race with Connect. Repeated observer attempts
        // must not report a live daemon as unreachable on that evidence.
        #[cfg(feature = "ui")]
        if !matches!(policy, HandshakePolicy::ReportCapacity)
            || !result
                .as_ref()
                .is_err_and(ControlError::is_connection_closed)
        {
            crate::daemon_health::connection(socket_path, &result, health_request);
        }
        result
    }

    pub fn from_stream(stream: UnixStream) -> Result<Self, ControlError> {
        let deadline =
            Instant::now() + Self::handshake_timeout(crate::device::is_bridge_stream(&stream));
        Self::from_stream_inner(
            stream,
            deadline,
            deadline.min(Instant::now() + io_timeout()),
        )
    }

    /// The primary's device, or any other device's bridge, gets the remote
    /// budget.
    pub(super) fn handshake_timeout(remote: bool) -> Duration {
        if remote || crate::device::is_remote() {
            REMOTE_HANDSHAKE_TIMEOUT
        } else {
            io_timeout()
        }
    }

    /// Handshake with a daemon that may still be restoring behind its bound
    /// listener. The reply may arrive as late as `deadline`, and never gets
    /// less time than an ordinary handshake.
    #[cfg(not(target_os = "macos"))]
    pub(crate) fn from_stream_until(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        let deadline = deadline.max(
            Instant::now() + Self::handshake_timeout(crate::device::is_bridge_stream(&stream)),
        );
        Self::from_stream_with_startup_budget(stream, deadline)
    }

    /// Complete hello within the remaining startup budget, including the write.
    pub(crate) fn from_stream_with_startup_budget(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_inner(
            stream,
            deadline,
            deadline.min(Instant::now() + io_timeout()),
        )
    }

    /// Consult the restoration deadline only if the ordinary hello budget runs out.
    pub(crate) fn from_stream_with_startup_deadline(
        stream: UnixStream,
        startup_deadline: impl FnOnce() -> Instant,
    ) -> Result<Self, ControlError> {
        let now = Instant::now();
        let budget = Self::handshake_timeout(crate::device::is_bridge_stream(&stream));
        Self::from_stream_at(
            stream,
            now + budget,
            now + io_timeout(),
            HandshakePolicy::Correlated(PROTOCOL_VERSION),
            Some(startup_deadline),
        )
    }

    pub fn from_stream_with_deadline(
        stream: UnixStream,
        deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_inner(stream, deadline, deadline)
    }

    /// Handshake with an update source at its own protocol number. Only the
    /// update source client calls this, for a number whose wire is this
    /// release's for the frozen lifecycle subset.
    pub(crate) fn from_stream_at_source_protocol(
        stream: UnixStream,
        deadline: Instant,
        protocol: u16,
    ) -> Result<Self, ControlError> {
        if !crate::update::source::is_qualified_source(protocol) {
            return Err(ControlError::UnsupportedVersion { actual: protocol });
        }
        Self::from_stream_at(
            stream,
            deadline,
            deadline,
            HandshakePolicy::Source(protocol),
            None::<fn() -> Instant>,
        )
    }

    fn from_stream_inner(
        stream: UnixStream,
        deadline: Instant,
        write_deadline: Instant,
    ) -> Result<Self, ControlError> {
        Self::from_stream_at(
            stream,
            deadline,
            write_deadline,
            HandshakePolicy::Correlated(PROTOCOL_VERSION),
            None::<fn() -> Instant>,
        )
    }

    pub(super) fn from_stream_at(
        stream: UnixStream,
        deadline: Instant,
        write_deadline: Instant,
        policy: HandshakePolicy,
        extend: Option<impl FnOnce() -> Instant>,
    ) -> Result<Self, ControlError> {
        crate::descriptor::keep_options_after_shutdown(std::os::fd::AsFd::as_fd(&stream))
            .map_err(ControlError::Configure)?;
        stream
            .set_read_timeout(Some(Self::handshake_timeout(
                crate::device::is_bridge_stream(&stream),
            )))
            .map_err(ControlError::Configure)?;
        stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        let mut client = HandshakeClient {
            stream,
            next_request_id: 1,
            policy,
        };
        let Greeted {
            protocol,
            run,
            capabilities,
            device_id,
        } = client.handshake(deadline, write_deadline, extend)?;
        client
            .stream
            .set_read_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        client
            .stream
            .set_write_timeout(Some(io_timeout()))
            .map_err(ControlError::Configure)?;
        Ok(Self {
            stream: client.stream,
            run,
            device_id,
            protocol,
            capabilities,
            next_request_id: client.next_request_id,
            requests_written: 0,
            observed: VecDeque::new(),
            observed_model: VecDeque::new(),
            #[cfg(feature = "ui")]
            inventory_backlog: Default::default(),
            #[cfg(feature = "ui")]
            workspace_backlog: Default::default(),
            observed_notifications: VecDeque::new(),
            mobile_watch: None,
            mobile_changed: false,
            observed_work: None,
            observed_device_stats: None,
            observed_conversation: None,
            attached_chats: BTreeSet::new(),
            terminal_streams: BTreeSet::new(),
            device_peer: None,
            attachment: None,
            redial: None,
            #[cfg(feature = "ui")]
            given_up: None,
        })
    }
}

/// Extend a timed-out hello read inside the frame reader, which still holds
/// any prefix or payload bytes already received on this connection.
struct HandshakeReplyReader<'a, F> {
    reader: DeadlineReader<'a>,
    extend: &'a mut Option<F>,
}

impl<F: FnOnce() -> Instant> Read for HandshakeReplyReader<'_, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let result = self.reader.read(buffer);
        if result.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        }) && let Some(extend) = self.extend.take()
        {
            let deadline = extend();
            if deadline > self.reader.deadline {
                self.reader.deadline = deadline;
                return self.reader.read(buffer);
            }
        }
        result
    }
}

#[derive(Clone, Copy)]
pub(super) enum HandshakePolicy {
    Correlated(u16),
    Source(u16),
    ReportCapacity,
}

impl HandshakePolicy {
    /// The protocol of the first greeting.
    fn protocol(self) -> u16 {
        match self {
            Self::Correlated(protocol) | Self::Source(protocol) => protocol,
            Self::ReportCapacity => PROTOCOL_VERSION,
        }
    }
}

struct HandshakeClient {
    stream: UnixStream,
    next_request_id: u64,
    policy: HandshakePolicy,
}

/// A daemon's answer to one greeting.
enum Answer {
    Greeted(Greeted),
    /// It wants to be greeted in this older protocol.
    Older(u16),
}

/// What a daemon that took a greeting said about itself.
struct Greeted {
    protocol: u16,
    run: DaemonRun,
    capabilities: Capabilities,
    device_id: Option<crate::device::DeviceId>,
}

impl HandshakeClient {
    /// Greets the daemon in the policy's protocol, and once more in the
    /// daemon's own if that is an older one this build still speaks.
    fn handshake(
        &mut self,
        deadline: Instant,
        write_deadline: Instant,
        mut extend: Option<impl FnOnce() -> Instant>,
    ) -> Result<Greeted, ControlError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let mut protocol = self.policy.protocol();
        loop {
            match self.greet(protocol, request_id, deadline, write_deadline, &mut extend)? {
                Answer::Greeted(greeted) => return Ok(greeted),
                Answer::Older(older) => protocol = older,
            }
        }
    }

    fn greet(
        &mut self,
        protocol: u16,
        request_id: u64,
        deadline: Instant,
        write_deadline: Instant,
        extend: &mut Option<impl FnOnce() -> Instant>,
    ) -> Result<Answer, ControlError> {
        let remote = match self.policy {
            HandshakePolicy::Correlated(_) | HandshakePolicy::ReportCapacity => {
                crate::device::remote_handshake(&self.stream)
            }
            HandshakePolicy::Source(_) => None,
        };
        if let Some(remote) = &remote {
            remote.admit()?;
        }
        let request = ClientEnvelope {
            version: protocol,
            request_id,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: None,
                resume: Vec::new(),
            },
        };
        // Defaults keep the original five-second write budget, including when
        // remote handshakes allow longer reads. Explicit callers retain their
        // own complete operation deadline for both directions.
        let mut writer = DeadlineWriter::new(&mut self.stream, write_deadline);
        let offer = match self.policy {
            HandshakePolicy::Source(protocol)
                if protocol >= crate::terminal_ipc::named::INTERRUPTION_IMPACT_HELLO_PROTOCOL =>
            {
                use crate::terminal_ipc::capabilities::Capability;
                Capabilities::only(Capability::UpdateInterruptionImpact)
                    .with(Capability::ChatReopens)
            }
            HandshakePolicy::Source(_) => Capabilities::default(),
            _ if protocol >= OLDEST_PROTOCOL => Capabilities::for_control_client(),
            _ => Capabilities::default(),
        };
        let negotiates = offer != Capabilities::default();
        encoding_for(protocol, || {
            if negotiates {
                write_frame(&mut writer, &offer.with_frame(request))
            } else {
                write_frame(&mut writer, &request)
            }
        })?;
        let started = Instant::now();
        let mut reader = HandshakeReplyReader {
            reader: DeadlineReader::new(&mut self.stream, deadline),
            extend,
        };
        let Hello {
            mut envelope,
            capabilities: answer,
            device_id,
            turn,
        }: Hello<ServerEnvelope> = read_answer(&mut reader, MAX_FRAME_BYTES)
            .map_err(|error| {
                reply_error(
                    error,
                    Some(reader.reader.deadline.saturating_duration_since(started)),
                )
            })?
            .ok_or(ControlError::ConnectionClosed)?;
        let protocol = match Greeting::of(&envelope, protocol, request_id) {
            Greeting::Answered(protocol) => protocol,
            Greeting::Again(older) => return Ok(Answer::Older(older)),
        };
        // One that leaves may take the connection and say only that.
        if matches!(envelope.message, ServerMessage::HostShuttingDown) {
            return Err(ControlError::ConnectionClosed);
        }
        if envelope.version == protocol
            && let ServerMessage::Error(error) = &mut envelope.message
        {
            error.adapt_legacy_refusal(protocol);
        }
        // Or say why, without having read what it was asked.
        if envelope.request_id.is_none()
            && let ServerMessage::Error(error) = &envelope.message
        {
            let refusal = ControlError::ConnectionRejected {
                code: error.code,
                message: error.message.clone(),
                retryable: error.retryable,
            };
            if refusal.is_daemon_changing() {
                return Err(refusal);
            }
        }
        // The accept loop can reject a client before reading Connect. Only
        // observers opt into handling this separate, uncorrelated reply.
        if matches!(self.policy, HandshakePolicy::ReportCapacity)
            && envelope.version == protocol
            && envelope.request_id.is_none()
            && envelope.proof.is_complete()
            && let ServerMessage::Error(error) = &envelope.message
            && error.code == ProtocolErrorCode::QueueFull
        {
            return Err(ControlError::ConnectionRejected {
                code: error.code,
                message: error.message.clone(),
                retryable: error.retryable,
            });
        }
        let proof =
            validate_handshake(&envelope, protocol, request_id).map_err(|error| match error {
                HandshakeError::InvalidReply(ReplyError::UnsupportedVersion { actual }) => {
                    ControlError::UnsupportedVersion { actual }
                }
                HandshakeError::InvalidReply(ReplyError::RequestIdMismatch {
                    expected,
                    actual,
                }) => ControlError::RequestIdMismatch { expected, actual },
                HandshakeError::InvalidReply(ReplyError::IncompleteProof) => {
                    ControlError::IncompleteProof
                }
                HandshakeError::InvalidReply(ReplyError::ProofMismatch) => {
                    ControlError::ProofMismatch
                }
                HandshakeError::Remote(error) => ControlError::Remote {
                    code: error.code,
                    message: error.message.clone(),
                    retryable: error.retryable,
                },
                HandshakeError::UnexpectedMessage(message) => ControlError::UnexpectedMessage {
                    expected: "the connect response",
                    actual: message_name(message),
                },
            })?;
        let capabilities = if negotiates {
            offer.intersect(answer.map_err(FrameError::from)?.unwrap_or_default())
        } else {
            Capabilities::default()
        };
        let identity = crate::terminal_ipc::capabilities::Capability::DeviceIdentity;
        let device_id = device_id.filter(|_| capabilities.contains(identity));
        if let Some(remote) = remote {
            remote.verify(device_id)?;
        } else if offer.contains(identity)
            && let Some(local) = crate::device::local_handshake(&self.stream)
        {
            local.record(device_id);
        }
        let run = DaemonRun {
            proof: proof.clone(),
            turn,
        };
        Ok(Answer::Greeted(Greeted {
            protocol,
            run,
            capabilities,
            device_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn connect_with_hangup_before_honors_caller_deadline_and_delivers_hangup() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("silent.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let accept = std::thread::spawn(move || {
            // Accept and hold the connection open and silent until the client
            // returns, so EOF can never race with the caller's deadline.
            let _held = listener.accept().ok();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let delivered = Arc::new(AtomicBool::new(false));
        let delivered_flag = delivered.clone();
        let started = Instant::now();
        let err = ControlClient::connect_with_hangup_before(
            &socket,
            started + Duration::from_millis(150),
            move |_hangup| {
                delivered_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .expect_err("silent server must time out");
        let elapsed = started.elapsed();

        assert!(
            delivered.load(Ordering::SeqCst),
            "hangup handle must be delivered before waiting for handshake"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "deadline was ignored: waited {elapsed:?} (err: {err})"
        );
        assert!(
            super::super::is_timeout_error(&err),
            "expected a timeout error, got: {err:?}"
        );

        // An already-expired deadline fails promptly without blocking.
        let expired_start = Instant::now();
        let expired = ControlClient::connect_with_hangup_before(
            &socket,
            expired_start - Duration::from_millis(10),
            |_| Ok(()),
        )
        .expect_err("already-expired deadline must fail");
        assert!(
            super::super::is_timeout_error(&expired)
                || matches!(
                    expired,
                    ControlError::Connect(ref io) if io.kind() == io::ErrorKind::TimedOut
                ),
            "expected a timeout error for already-expired deadline, got: {expired:?}"
        );
        assert!(expired_start.elapsed() < Duration::from_secs(1));

        let _ = release_tx.send(());
        let _ = accept.join();
    }
}
