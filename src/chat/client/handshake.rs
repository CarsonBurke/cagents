//! Daemon chat connection handshakes, restore, direct resume, and retained actor resume.

use super::*;

pub(super) enum HandshakeError {
    Protocol(ipc::ProtocolError),
    /// No response from a different proof can attach. Only its well-framed
    /// explicit refusal can describe why an initial hard target was rejected.
    ProofChanged(Option<ipc::ProtocolError>),
    /// The daemon took the connection but its answer did not arrive before the
    /// read timeout.
    Unanswered(String),
    Transport(String),
}
impl From<String> for HandshakeError {
    fn from(message: String) -> Self {
        Self::Transport(message)
    }
}
impl From<&str> for HandshakeError {
    fn from(message: &str) -> Self {
        Self::Transport(message.into())
    }
}
pub(super) fn receive(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, String> {
    receive_handshake(stream, codec, request_id, proof, timeout)
        .map_err(HandshakeError::into_message)
}

impl HandshakeError {
    pub(super) fn into_message(self) -> String {
        match self {
            Self::Protocol(error) => error.message,
            Self::ProofChanged(_) => "Daemon proof changed".into(),
            Self::Unanswered(message) | Self::Transport(message) => message,
        }
    }

    pub(super) fn into_start_failure(self) -> StartFailure {
        match self {
            Self::Protocol(error) => start_failure(error),
            Self::ProofChanged(error) => StartFailure::retry(
                error.map_or_else(|| "Daemon proof changed".into(), |error| error.message),
            ),
            Self::Unanswered(message) | Self::Transport(message) => StartFailure::retry(message),
        }
    }
}
pub(super) fn receive_start(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
) -> Result<ServerResponse, StartFailure> {
    receive_start_with_timeout(stream, codec, request_id, proof, CHAT_ATTACH_TIMEOUT)
}

pub(super) fn receive_start_with_timeout(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, StartFailure> {
    receive_handshake(stream, codec, request_id, proof, timeout)
        .map_err(HandshakeError::into_start_failure)
}

/// Resolve against the daemon that authenticated this connection. An
/// existing-only lookup has no fallback to the request that can restart Codex.
pub(super) fn send_upgrade_chat(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: &HostSessionProof,
    source: Session,
    existing_only: bool,
    can_resolve_existing: bool,
) -> Result<(), StartFailure> {
    use ipc::named::{NamedEnvelope, ResolveExistingChat};

    if existing_only {
        if !can_resolve_existing {
            return Err(StartFailure::retry(
                "Update this device's daemon to rejoin this saved conversation without restarting it.",
            ));
        }
        let request = NamedEnvelope::new(
            codec.protocol(),
            request_id,
            proof.clone(),
            ResolveExistingChat::CAPABILITY,
            ResolveExistingChat { source },
        )
        .map_err(|error| error.to_string())?;
        codec.write(stream, &request.wire())
    } else {
        codec.write(
            stream,
            &ClientEnvelope {
                version: codec.protocol(),
                request_id,
                proof: Some(proof.clone()),
                request: ClientRequest::ResolveUpgradeChat { source },
            },
        )
    }
    .map_err(|error| error.to_string().into())
}

pub(super) fn receive_upgrade_chat(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: &HostSessionProof,
    existing_only: bool,
) -> Result<ServerResponse, StartFailure> {
    let response = if existing_only {
        receive_handshake_decoding(
            stream,
            codec,
            request_id,
            Some(proof),
            CHAT_ATTACH_TIMEOUT,
            |bytes| {
                read_named_chat_reply::<ipc::named::ResolveExistingChat>(
                    bytes,
                    request_id,
                    |session| ServerResponse::UpgradeChatResolved { session },
                )
            },
        )
    } else {
        receive_handshake(stream, codec, request_id, Some(proof), CHAT_ATTACH_TIMEOUT)
    };
    // A missing owner means the daemon verified a saved chat that needs an
    // explicit reopen.
    response.map_err(|error| match error {
        HandshakeError::Protocol(error)
            if error.code == ipc::ProtocolErrorCode::TerminalNotFound && error.retryable =>
        {
            StartFailure {
                message: error.message,
                recovery: crate::chat::Recovery::DaemonLost,
            }
        }
        error => error.into_start_failure(),
    })
}
#[cfg(test)]
pub(super) fn receive_connect(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    expected: Option<&HostSessionProof>,
) -> Result<ServerResponse, StartFailure> {
    receive_handshake(stream, codec, request_id, expected, CHAT_ATTACH_TIMEOUT)
        .map_err(|error| connect_failure(error, expected.is_some()))
}
/// Why a native chat connection could not be opened, for a start whose
/// `Connect` named the daemon it `expected`, or none.
pub(super) fn connect_failure(error: HandshakeError, expected: bool) -> StartFailure {
    match error {
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error)) => {
            start_failure(error)
        }
        HandshakeError::ProofChanged(None) if expected => StartFailure {
            message: "Daemon proof changed".into(),
            recovery: crate::chat::Recovery::Blocked,
        },
        HandshakeError::ProofChanged(None) => StartFailure::retry("Daemon proof changed"),
        HandshakeError::Unanswered(message) | HandshakeError::Transport(message) => {
            StartFailure::retry(message)
        }
    }
}
/// An attach-only restore whose connection failed before its request was
/// written. A connection that closed or a handshake nobody answered reached
/// no daemon to ask, which says nothing of the conversation: the daemon, or
/// the device that hosts it, is out of reach for now, or the device has no
/// daemon running.
pub(super) fn attach_unasked(
    endpoint: DeviceEndpoint,
    error: HandshakeError,
    expected: bool,
) -> StartFailure {
    match error {
        HandshakeError::Unanswered(message) => StartFailure {
            message,
            recovery: crate::chat::Recovery::Unresponsive,
        },
        HandshakeError::Transport(message) => unreached(endpoint, message),
        error => connect_failure(error, expected),
    }
}
/// An attach-only restore that reached no daemon at `endpoint`. A device's
/// no-start bridge that reached the device and found no daemon running there
/// says so, since that isn't an outage to wait out.
pub(super) fn unreached(endpoint: DeviceEndpoint, message: String) -> StartFailure {
    if endpoint.existing_daemon_missing() {
        StartFailure {
            message: "The device is reachable, but its cagents daemon isn't running, so there was nothing to rejoin and nothing was started there.".into(),
            recovery: crate::chat::Recovery::DaemonStopped,
        }
    } else {
        StartFailure {
            message,
            recovery: crate::chat::Recovery::Unreached,
        }
    }
}
/// An account switch whose connection failed before its request was
/// written. Nothing was asked of the daemon, so the conversation it would
/// have moved is untouched whatever the cause, as with [`switch_unadmitted`]
/// for the readiness check before it.
pub(super) fn switch_unasked(error: HandshakeError) -> StartFailure {
    let (message, recovery) = match error {
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error))
            if error.is_daemon_busy() =>
        {
            (error.message, crate::chat::Recovery::Busy)
        }
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error))
            if error.code == ipc::ProtocolErrorCode::UnsupportedVersion =>
        {
            (error.message, crate::chat::Recovery::Unreached)
        }
        HandshakeError::Protocol(error) | HandshakeError::ProofChanged(Some(error)) => {
            (error.message, crate::chat::Recovery::NotAdmitted)
        }
        HandshakeError::ProofChanged(None) => (
            "Daemon proof changed".into(),
            crate::chat::Recovery::Unreached,
        ),
        HandshakeError::Unanswered(message) => (message, crate::chat::Recovery::Unresponsive),
        HandshakeError::Transport(message) => (message, crate::chat::Recovery::Unreached),
    };
    StartFailure { message, recovery }
}
/// Lets the person take back the send that started an automatic account
/// switch while the switch waits for the daemon.
///
/// Until the switch's request is written, cancelling keeps it from being
/// written at all. Once it is written, cancelling closes the connection's
/// write side: the daemon withdraws a switch still waiting for admission and
/// refuses it as [`crate::chat::Recovery::NotAdmitted`] over the read side, which
/// stays open, while a switch it had already admitted finishes and is
/// answered as usual on a connection that then closes.
#[derive(Clone, Debug, Default)]
pub struct SwitchCancel(pub(super) Arc<Mutex<SwitchRequest>>);

#[derive(Debug, Default)]
pub(super) struct SwitchRequest {
    pub(super) cancelled: bool,
    /// The switch's connection, from just before its request is written
    /// until its answer is read.
    pub(super) asked: Option<UnixStream>,
    pub(super) answered: bool,
}

/// How far a switch had gone when the person cancelled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancelled {
    /// Nothing was asked of the daemon, and nothing will be.
    BeforeAsking,
    /// The daemon was asked. Its answer says whether the switch was
    /// withdrawn in time; a switch that went ahead arrives on a connection
    /// that can no longer send.
    WhileWaiting,
    /// The daemon had already answered; its answer stands.
    AfterAnswer,
}

impl SwitchCancel {
    pub fn cancel(&self) -> Cancelled {
        let mut request = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let first = !std::mem::replace(&mut request.cancelled, true);
        if request.answered {
            Cancelled::AfterAnswer
        } else if let Some(stream) = &request.asked {
            if first {
                // Only the write side: the answer is still to be read.
                let _ = stream.shutdown(Shutdown::Write);
            }
            Cancelled::WhileWaiting
        } else {
            Cancelled::BeforeAsking
        }
    }

    /// Records that the switch's request is about to be written on `stream`,
    /// unless it was cancelled first. The returned guard records the answer
    /// once dropped, after which cancelling leaves the connection alone.
    pub(super) fn ask(&self, stream: &UnixStream) -> Result<SwitchAsked<'_>, StartFailure> {
        let mut request = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if request.cancelled {
            return Err(switch_withdrawn());
        }
        request.asked = Some(stream.try_clone().map_err(|error| StartFailure {
            message: error.to_string(),
            recovery: crate::chat::Recovery::NotAdmitted,
        })?);
        Ok(SwitchAsked(self))
    }

    /// The answer read was not the last: the switch will be asked for again,
    /// and until then cancelling keeps it from being asked.
    pub(super) fn ask_again(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).answered = false;
    }

    pub(super) fn cancelled(&self) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).cancelled
    }

    /// Plays the switch's request having been written on `stream`, and, with
    /// `answered`, its answer having been read, for a window's tests that
    /// answer the switch themselves.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn reached_for_test(&self, stream: &UnixStream, answered: bool) {
        let asked = self.ask(stream).expect("the switch was not cancelled");
        if !answered {
            std::mem::forget(asked);
        }
    }
}

pub(super) struct SwitchAsked<'a>(pub(super) &'a SwitchCancel);

impl Drop for SwitchAsked<'_> {
    fn drop(&mut self) {
        let mut request = self.0.0.lock().unwrap_or_else(|p| p.into_inner());
        request.asked = None;
        request.answered = true;
    }
}

/// A switch cancelled before anything was asked of the daemon.
pub(super) fn switch_withdrawn() -> StartFailure {
    StartFailure {
        message: "The send was cancelled before the account changed.".into(),
        recovery: crate::chat::Recovery::NotAdmitted,
    }
}

/// Opens a native chat connection with its `Connect` handshake, and returns
/// which daemon answered and what it understands. No request has been written
/// yet when this fails.
pub(super) fn connect_handshake(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    expected: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<(DaemonRun, Capabilities), HandshakeError> {
    use ipc::capabilities::{Capability, Hello};
    use ipc::named::{
        ChatAttachLean, ChatBranchBefore, ChatFind, ChatReadLean, ChatResumesAfterStop, ChatStop,
        ChatTaskStop, ResolveExistingChat,
    };

    let remote = crate::device::remote_handshake(stream);
    if let Some(remote) = &remote {
        remote.admit().map_err(|error| {
            HandshakeError::Protocol(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::PermissionDenied,
                error.to_string(),
                false,
            ))
        })?;
    }
    let local = remote
        .is_none()
        .then(|| crate::device::local_handshake(stream))
        .flatten();
    let mut capabilities = Capabilities::only(ResolveExistingChat::CAPABILITY)
        .with(ChatFind::CAPABILITY)
        .with(ChatStop::CAPABILITY)
        .with(ChatTaskStop::CAPABILITY)
        .with(ChatResumesAfterStop::CAPABILITY)
        .with(Capability::ChatClaudeSettings)
        .with(Capability::DaemonLeaving)
        .with(ChatBranchBefore::CAPABILITY)
        .with(ChatAttachLean::CAPABILITY)
        .with(ChatReadLean::CAPABILITY);
    if remote.is_some() || local.is_some() {
        capabilities = capabilities.with(Capability::DeviceIdentity);
    }
    let expected_id = remote.as_ref().and_then(|remote| remote.expected_id());
    let mut answered = Capabilities::default();
    let (mut device_id, mut turn) = (None, None);
    let response = loop {
        let connect = ClientEnvelope {
            version: codec.protocol(),
            request_id: 1,
            proof: None,
            request: ClientRequest::Connect {
                expected_host: expected.cloned(),
                resume: Vec::new(),
            },
        };
        codec
            .write(
                &mut DeadlineWriter::new(stream, Instant::now() + CHAT_IO_TIMEOUT),
                &capabilities.with_device_id(connect, expected_id),
            )
            .map_err(|e| e.to_string())?;
        #[cfg(feature = "ui")]
        let health_request = crate::daemon_health::begin();
        let answer = read_answer(stream, codec, timeout, |bytes| {
            let hello = Hello::decode_answer(bytes)?;
            if remote.is_some()
                && let Err(error) = hello.capabilities
            {
                return Err(error.into());
            }
            answered = hello.capabilities.ok().flatten().unwrap_or_default();
            turn = hello.turn;
            device_id = hello
                .device_id
                .filter(|_| answered.contains(Capability::DeviceIdentity));
            Ok(hello.envelope)
        })?;
        match Greeting::of(&answer, codec.protocol(), 1) {
            Greeting::Answered(protocol) => codec.speak(protocol),
            Greeting::Again(protocol) => {
                codec.speak(protocol);
                continue;
            }
        }
        break accept_answer(
            stream,
            answer,
            codec.protocol(),
            1,
            expected,
            #[cfg(feature = "ui")]
            health_request,
        )?;
    };
    match response {
        ServerResponse::Connected { proof, .. } => {
            if let Some(remote) = remote {
                remote.verify(device_id).map_err(|error| {
                    HandshakeError::Protocol(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::PermissionDenied,
                        error.to_string(),
                        false,
                    ))
                })?;
            } else if let Some(local) = local {
                local.record(device_id);
            }
            Ok((DaemonRun { proof, turn }, answered))
        }
        _ => Err("Daemon did not complete native chat handshake".into()),
    }
}
/// Opens a native chat on `stream`, handshaking only a bare connection, and
/// returns the stream with its daemon and what both understand. A proven
/// connection meets `expected` as the daemon would have answered its `Connect`.
pub(super) fn chat_handshake(
    stream: ChatStream,
    codec: &mut FrameCodec,
    expected: Option<&HostSessionProof>,
    intent: Intent,
) -> Result<(UnixStream, DaemonRun, Capabilities), HandshakeError> {
    let stream = match stream {
        ChatStream::Bare(stream) if intent == Intent::OpenHistory => {
            crate::control::ControlClient::from_stream_with_deadline(
                stream,
                Instant::now() + CHAT_ATTACH_TIMEOUT,
            )
            .map_err(|error| HandshakeError::Transport(error.to_string()))?
            .into()
        }
        stream => stream,
    };
    let (stream, run, capabilities) = match stream {
        ChatStream::Bare(mut stream) => {
            let (run, capabilities) =
                connect_handshake(&mut stream, codec, expected, CHAT_ATTACH_TIMEOUT)?;
            (stream, run, capabilities)
        }
        ChatStream::Proven {
            stream,
            protocol,
            run,
            capabilities,
        } => {
            codec.speak(protocol);
            if intent == Intent::OpenHistory
                && !capabilities.contains(ipc::named::ChatOpenHistory::CAPABILITY)
                && !capabilities.contains(ipc::named::ChatAttachLean::CAPABILITY)
            {
                return Err(
                    "Update this device's daemon to open this saved conversation read-only.".into(),
                );
            }
            if let Some(expected) = expected {
                ipc::validate_proof(Some(expected), &run.proof)
                    .map_err(|error| HandshakeError::ProofChanged(Some(error)))?;
            }
            (stream, run, capabilities)
        }
    };
    set_chat_timeouts(&stream)?;
    Ok((stream, run, capabilities))
}

pub(super) fn read_history_attachment(
    bytes: &[u8],
    request_id: u64,
) -> Result<ServerEnvelope, ipc::FrameError> {
    use ipc::named::{ChatOpenHistory, ChatOpenHistoryReply};
    read_named_chat_reply::<ChatOpenHistory>(
        bytes,
        request_id,
        |ChatOpenHistoryReply { session, snapshot }| ServerResponse::ChatAttached {
            session,
            snapshot,
        },
    )
}

pub(super) fn read_lean_attachment(
    bytes: &[u8],
    request_id: u64,
    sections_out: &mut Option<crate::chat::lean::SectionDigests>,
) -> Result<ServerEnvelope, ipc::FrameError> {
    use ipc::named::{ChatAttachLean, ChatAttachLeanReply};
    read_named_chat_reply::<ChatAttachLean>(
        bytes,
        request_id,
        |ChatAttachLeanReply {
             session,
             mut snapshot,
             subagents,
             sections,
         }| {
            crate::chat::lean::install_stripped_snapshot(&mut snapshot, subagents, None, None);
            *sections_out = Some(sections);
            ServerResponse::ChatAttached { session, snapshot }
        },
    )
}

pub(super) fn read_named_chat_reply<R: ipc::named::Operation>(
    bytes: &[u8],
    request_id: u64,
    response: impl FnOnce(R::Reply) -> ServerResponse,
) -> Result<ServerEnvelope, ipc::FrameError> {
    use ipc::named::Frame;
    match Frame::<ServerEnvelope>::decode(bytes)?.plain_last_word() {
        Frame::Named(reply)
            if reply.capability() == Some(R::CAPABILITY) && reply.request_id == request_id =>
        {
            // A payload reads the same whatever protocol the connection speaks.
            let payload = ipc::decoding_from(PROTOCOL_VERSION, || reply.decode_payload())?;
            let response = response(payload);
            Ok(ServerEnvelope {
                version: reply.version,
                request_id: Some(reply.request_id),
                proof: reply.proof,
                message: ServerMessage::Response { response },
            })
        }
        // The normal attach loop handles early chat updates and a correlated
        // refusal. A baseline attach success cannot prove this operation.
        Frame::Baseline(envelope)
            if !matches!(envelope.message, ServerMessage::Response { .. }) =>
        {
            Ok(envelope)
        }
        _ => Err(postcard::Error::DeserializeBadEncoding.into()),
    }
}

pub(super) fn set_chat_timeouts(stream: &UnixStream) -> Result<(), String> {
    crate::descriptor::set_read_timeout_or_hangup(stream, Some(CHAT_ATTACH_TIMEOUT))
        .map_err(|e| e.to_string())?;
    crate::descriptor::set_write_timeout_or_hangup(stream, Some(CHAT_IO_TIMEOUT))
        .map_err(|e| e.to_string())
}

pub(super) fn receive_handshake(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
) -> Result<ServerResponse, HandshakeError> {
    receive_handshake_decoding(stream, codec, request_id, proof, timeout, |bytes| {
        ipc::named::Frame::decode(bytes)?.baseline()
    })
}

pub(super) fn receive_handshake_decoding(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    timeout: Duration,
    decode: impl FnOnce(&[u8]) -> Result<ServerEnvelope, ipc::FrameError>,
) -> Result<ServerResponse, HandshakeError> {
    #[cfg(feature = "ui")]
    let health_request = crate::daemon_health::begin();
    let answer = read_answer(stream, codec, timeout, decode)?;
    accept_answer(
        stream,
        answer,
        codec.protocol(),
        request_id,
        proof,
        #[cfg(feature = "ui")]
        health_request,
    )
}

fn read_answer(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    timeout: Duration,
    decode: impl FnOnce(&[u8]) -> Result<ServerEnvelope, ipc::FrameError>,
) -> Result<ServerEnvelope, HandshakeError> {
    #[cfg(feature = "ui")]
    let health_request = crate::daemon_health::begin();
    let frame = codec.read_decoding(
        &mut DeadlineReader::new(stream, Instant::now() + timeout),
        decode,
    );
    #[cfg(feature = "ui")]
    match &frame {
        Err(error) => crate::daemon_health::frame_with_budget(
            stream,
            Some(error),
            health_request,
            Some(timeout),
        ),
        Ok(None) => crate::daemon_health::disconnected(stream, health_request),
        _ => {}
    }
    frame
        .map_err(|error| {
            let unanswered = frame_timed_out(&error);
            let message = frame_read_error(error, timeout);
            if unanswered {
                HandshakeError::Unanswered(message)
            } else {
                HandshakeError::Transport(message)
            }
        })?
        .ok_or_else(|| "Daemon disconnected".into())
}

fn accept_answer(
    stream: &UnixStream,
    envelope: ServerEnvelope,
    protocol: u16,
    request_id: u64,
    proof: Option<&HostSessionProof>,
    #[cfg(feature = "ui")] health_request: crate::daemon_health::Request,
) -> Result<ServerResponse, HandshakeError> {
    // The last word of a daemon that leaves, in place of its greeting or of an
    // answer. It says no more than a connection that ends.
    if matches!(envelope.message, ServerMessage::HostShuttingDown) {
        #[cfg(feature = "ui")]
        crate::daemon_health::disconnected(stream, health_request);
        return Err("Daemon disconnected".into());
    }
    match validate_reply(&envelope, protocol, request_id) {
        Ok(()) => {}
        Err(ReplyError::UnsupportedVersion { actual }) => {
            #[cfg(feature = "ui")]
            crate::daemon_health::incompatible_stream(stream, actual, health_request);
            #[cfg(not(feature = "ui"))]
            let _ = (stream, actual);
            return Err("Daemon version mismatch; use matched cagents executables".into());
        }
        Err(ReplyError::RequestIdMismatch { .. }) => {
            return Err("Unexpected daemon response ordering".into());
        }
        Err(ReplyError::IncompleteProof | ReplyError::ProofMismatch) => {
            return Err(HandshakeError::ProofChanged(None));
        }
    }
    if proof.is_some_and(|proof| proof != &envelope.proof) {
        return Err(HandshakeError::ProofChanged(match envelope.message {
            ServerMessage::Error(error) => Some(error),
            _ => None,
        }));
    }
    match envelope.message {
        ServerMessage::Response { response } => {
            #[cfg(feature = "ui")]
            crate::daemon_health::frame(stream, None, health_request);
            Ok(response)
        }
        ServerMessage::Error(error) => {
            #[cfg(feature = "ui")]
            crate::daemon_health::frame(stream, None, health_request);
            Err(HandshakeError::Protocol(error))
        }
        _ => Err("Unexpected daemon handshake frame".into()),
    }
}

/// The window's native configuration for standalone starts and resumes that do
/// not take over a terminal's conversation.
pub(super) fn native_environment(
    session: &Session,
    standalone: bool,
    capabilities: Capabilities,
) -> ipc::ChatExecutionEnvironment {
    let mut environment = if standalone && session.terminal.is_none() {
        let provider = session.launch.provider;
        let mut environment =
            crate::model::agent_recovery::fresh_native_environment(provider, false);
        // A daemon from before these were known refuses the chat over them. A
        // new chat's recipe still has those that can be saved.
        if !capabilities.contains(ipc::capabilities::Capability::ChatClaudeSettings) {
            environment.retain(|name, _| {
                !crate::model::agent_recovery::documented_claude_setting(provider, name)
            });
        }
        environment
    } else {
        BTreeMap::new()
    };
    session.launch.recipe.withhold_environment(&mut environment);
    ipc::ChatExecutionEnvironment(environment)
}

/// The saved descriptor can ask the daemon to prove an intentional Codex park.
/// Only the daemon can establish that the old writer stopped.
pub fn is_parked_codex_retry_source(session: &Session) -> bool {
    session.terminal.is_none()
        && matches!(
            session.native_continuity,
            crate::chat::NativeContinuity::Durable { .. }
        )
        && session.has_valid_native_continuity()
}

/// Works out how a saved card rejoins its conversation, and returns the request
/// that does it.
///
/// The saved proof names the daemon incarnation that was hosting the
/// conversation. An application update replaces the executables and restarts
/// the daemon, so after one every saved proof is stale by definition and an
/// exact attach can only be refused. Attaching is therefore conditional on the
/// live proof; the daemon's own upgrade checkpoint is the second chance; and
/// starting the provider again on the saved conversation id is the answer when
/// neither holds, because the conversation itself is on disk and the provider
/// is the thing that can read it back.
#[cfg(test)]
pub(super) fn restore(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    session: Session,
    upgrade_recovery: &mut Option<(Session, Session)>,
    resumed_from: &mut Option<Session>,
    intent: Intent,
    capabilities: Capabilities,
    resume_origin: Option<&ipc::PaneResumeOrigin>,
    wake: &dyn Fn(Wake),
) -> Result<ClientRequest, StartFailure> {
    restore_with_environment(
        stream,
        codec,
        attach_request,
        proof,
        session,
        upgrade_recovery,
        resumed_from,
        intent,
        capabilities,
        resume_origin,
        wake,
        true,
    )
}

/// How a refusal to start a saved chat's agent again begins.
const NOT_REOPENED: &str = "The saved conversation could not be reopened";

/// Whether `message` says that a saved chat's agent couldn't be started
/// again, rather than that its running agent couldn't be joined.
pub fn says_not_reopened(message: &str) -> bool {
    message.starts_with(NOT_REOPENED)
}

/// The chats the daemon runs now, as it describes them itself.
fn hosted_chats(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
) -> Result<Vec<Session>, StartFailure> {
    let inventory_deadline = Instant::now() + CHAT_ATTACH_TIMEOUT;
    crate::terminal_ipc::ChatInventoryPage::collect(
        |request| {
            let request_id = *attach_request;
            *attach_request += 1;
            codec
                .write(
                    &mut DeadlineWriter::new(
                        stream,
                        inventory_deadline.min(Instant::now() + CHAT_IO_TIMEOUT),
                    ),
                    &ClientEnvelope {
                        version: codec.protocol(),
                        request_id,
                        proof: Some(proof.clone()),
                        request,
                    },
                )
                .map_err(|error| error.to_string())?;
            let remaining = inventory_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(StartFailure::retry("Timed out reading the chat inventory"));
            }
            receive_start_with_timeout(stream, codec, request_id, Some(proof), remaining)
        },
        StartFailure::from,
    )
}

/// The daemon's own description of the chat `session` describes, where the
/// daemon runs it. A pane can hold an earlier one than the daemon has since
/// published, and is refused for good with that. Joining is all this allows.
fn hosted_successor(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    session: &Session,
) -> Option<Session> {
    let hosted = hosted_chats(stream, codec, attach_request, proof)
        .and_then(|sessions| {
            set_chat_timeouts(stream)
                .map(|()| sessions)
                .map_err(Into::into)
        })
        .ok()?
        .into_iter()
        .find(|hosted| hosted.id == session.id)?;
    (hosted.proof.as_ref() == Some(proof)
        && hosted.launch.provider == session.launch.provider
        && (session.launch.session_id.is_none()
            || hosted.launch.session_id == session.launch.session_id)
        && (hosted == *session || UpgradeRecovery::candidate(session, &hosted).is_some()))
    .then_some(hosted)
}

pub(super) fn restore_with_environment(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    mut session: Session,
    upgrade_recovery: &mut Option<(Session, Session)>,
    resumed_from: &mut Option<Session>,
    intent: Intent,
    capabilities: Capabilities,
    resume_origin: Option<&ipc::PaneResumeOrigin>,
    wake: &dyn Fn(Wake),
    standalone: bool,
) -> Result<ClientRequest, StartFailure> {
    let can_resolve_existing = capabilities.contains(ipc::named::ResolveExistingChat::CAPABILITY);
    let retry_explicit_start = intent == Intent::RetryStart;
    let existing_only = intent == Intent::RestoreExisting;
    if session.proof.as_ref() == Some(proof) && !retry_explicit_start {
        return Ok(ClientRequest::ChatAttach { session });
    }
    if retry_explicit_start && is_parked_codex_retry_source(&session) {
        if !session
            .proof
            .as_ref()
            .is_some_and(|prior| prior != proof && prior.boot_id == proof.boot_id)
        {
            return Err(
                "The background service cannot verify how Codex stopped. Your draft is kept."
                    .into(),
            );
        }
        let request_id = *attach_request;
        *attach_request += 1;
        send_upgrade_chat(
            stream,
            codec,
            request_id,
            proof,
            session.clone(),
            true,
            can_resolve_existing,
        )?;
        let reopened = match receive_upgrade_chat(stream, codec, request_id, proof, true) {
            Ok(ServerResponse::UpgradeChatResolved { session }) => session,
            // An older daemon's generic preparation can allocate a different
            // successor. Ask to reopen only when this daemon proved the stop.
            Err(failure) if failure.recovery == crate::chat::Recovery::DaemonLost => {
                match startup_request(
                    stream,
                    codec,
                    attach_request,
                    proof,
                    prepare_resume_request(session.clone(), resume_origin, false),
                )? {
                    ServerResponse::ChatResumePrepared { session } => session,
                    _ => {
                        return Err(
                            "The daemon did not prepare the saved Codex conversation.".into()
                        );
                    }
                }
            }
            Err(failure) => return Err(failure),
            Ok(_) => return Err("The daemon did not resolve the saved Codex conversation.".into()),
        };
        let mut expected = session.clone();
        expected.proof = Some(proof.clone());
        if reopened != expected {
            return Err("The daemon changed the saved Codex conversation during reopen.".into());
        }
        *upgrade_recovery = Some((session, reopened.clone()));
        return Ok(ClientRequest::ChatAttach { session: reopened });
    }
    if crate::upgrade::floor::load().is_ok_and(|ledger| {
        ledger
            .resume_source(&session)
            .is_some_and(|original| original.launch.session_id.is_none())
    }) {
        return Err(StartFailure::retry(
            "This conversation was stopped for the update before it recorded a conversation. Its saved pane is kept; start a fresh conversation from the pane.",
        ));
    }
    let mut refusal: Option<StartFailure> = None;
    if retry_explicit_start
        || !session
            .proof
            .as_ref()
            .is_some_and(HostSessionProof::is_complete)
    {
        // Shared panes can be published before their first attachment records
        // ownership. Recover the daemon's exact descriptor before considering
        // a restart; a missing presentation proof does not mean no writer exists.
        let sessions = hosted_chats(stream, codec, attach_request, proof)?;
        set_chat_timeouts(stream)?;
        if let Some(hosted) = sessions.into_iter().find(|hosted| hosted.id == session.id) {
            if hosted.proof.as_ref() != Some(proof)
                || hosted.launch.provider != session.launch.provider
                || (hosted.launch.recipe != session.launch.recipe
                    && !session.resolved_to_owned_codex_listener(&hosted))
                || (session.launch.session_id.is_some()
                    && session.launch.session_id != hosted.launch.session_id)
            {
                return Err("The hosted chat does not match the exact saved conversation".into());
            }
            // Another window can have opened a finished run's transcript since
            // this one was refused it.
            if retry_explicit_start
                && hosted.is_saved_claude_history()
                && hosted != session
                && hosted.is_saved_history_projection_of(&session)
            {
                *upgrade_recovery = Some((session, hosted.clone()));
                return Ok(ClientRequest::ChatAttach { session: hosted });
            }
            if retry_explicit_start
                && crate::chat::supports_retained_json_lines(session.launch.provider)
            {
                // A lost successful reply attaches the existing owner. A
                // genuinely failed named initialization may instead retain an
                // exact unfinished Close; only normal authenticated resume
                // preparation can finish it and return the original request.
                let request_id = *attach_request;
                *attach_request += 1;
                codec
                    .write(
                        stream,
                        &ClientEnvelope {
                            version: codec.protocol(),
                            request_id,
                            proof: Some(proof.clone()),
                            request: prepare_resume_request(hosted.clone(), resume_origin, false),
                        },
                    )
                    .map_err(|error| error.to_string())?;
                let prepared = match receive_start(stream, codec, request_id, Some(proof))? {
                    ServerResponse::ChatResumePrepared { session } => session,
                    _ => {
                        return Err(
                            "The failed start did not receive exact resume preparation".into()
                        );
                    }
                };
                if prepared == hosted {
                    if hosted.is_saved_claude_history() {
                        if hosted != session {
                            return Err(
                                "The saved-history reader changed the explicit retry request"
                                    .into(),
                            );
                        }
                        let execution_environment =
                            native_environment(&hosted, standalone, capabilities);
                        return Ok(ClientRequest::ChatStart {
                            session: hosted,
                            source: None,
                            terminate_source: false,
                            execution_environment,
                        });
                    }
                    return Ok(ClientRequest::ChatAttach { session: hosted });
                }
                if prepared == session {
                    let execution_environment =
                        native_environment(&prepared, standalone, capabilities);
                    return Ok(ClientRequest::ChatStart {
                        session: prepared,
                        source: None,
                        terminate_source: false,
                        execution_environment,
                    });
                }
                return Err("Resume preparation changed the exact failed-start request".into());
            }
            return Ok(ClientRequest::ChatAttach { session: hosted });
        }
    }
    if session
        .proof
        .as_ref()
        .is_some_and(HostSessionProof::is_complete)
    {
        let request_id = *attach_request;
        *attach_request += 1;
        send_upgrade_chat(
            stream,
            codec,
            request_id,
            proof,
            session.clone(),
            existing_only,
            can_resolve_existing,
        )?;
        match receive_upgrade_chat(stream, codec, request_id, proof, existing_only) {
            Ok(ServerResponse::UpgradeChatResolved { session: restored })
                if restored.id == session.id
                    && restored.proof.as_ref() == Some(proof)
                    && restored.launch.provider == session.launch.provider =>
            {
                // A finished run that could not be read before opens as its
                // transcript now. Only a retry from that starts a provider.
                if retry_explicit_start
                    && restored.is_saved_claude_history()
                    && !(restored != session && restored.is_saved_history_projection_of(&session))
                {
                    if restored != session {
                        return Err(
                            "The saved-history reader changed the explicit retry request".into(),
                        );
                    }
                    let execution_environment =
                        native_environment(&restored, standalone, capabilities);
                    return Ok(ClientRequest::ChatStart {
                        session: restored,
                        source: None,
                        terminate_source: false,
                        execution_environment,
                    });
                }
                if session != restored {
                    if UpgradeRecovery::candidate(&session, &restored).is_none() {
                        return Err("The daemon's upgrade replacement changed the saved conversation configuration".into());
                    }
                    *upgrade_recovery = Some((session, restored.clone()));
                }
                return Ok(ClientRequest::ChatAttach { session: restored });
            }
            Ok(_) => {
                refusal = Some(StartFailure {
                    message: "The daemon answered this chat's upgrade lineage with a different conversation.".into(),
                    recovery: crate::chat::Recovery::Blocked,
                });
            }
            Err(failure)
                if failure.recovery == crate::chat::Recovery::DaemonLost
                    && !retry_explicit_start =>
            {
                return Err(failure);
            }
            // A daemon an installer stopped and restarted never wrote an
            // upgrade checkpoint, which is the ordinary case after an
            // application update rather than a reason to give up.
            Err(message) => refusal = Some(message),
        }
    }
    if crate::upgrade::floor::load().is_ok_and(|ledger| ledger.resume_source(&session).is_some()) {
        return Err(StartFailure::retry(
            "This conversation was stopped for the update. Its saved files are kept; the transcript preview could not be attached. Nothing was restarted.",
        ));
    }
    if existing_only {
        if refusal
            .as_ref()
            .is_some_and(|refusal| refusal.recovery == crate::chat::Recovery::Blocked)
            && let Some(hosted) = hosted_successor(stream, codec, attach_request, proof, &session)
        {
            if hosted != session {
                *upgrade_recovery = Some((session, hosted.clone()));
            }
            return Ok(ClientRequest::ChatAttach { session: hosted });
        }
        // Read-only restoration must not start a provider, nor turn a typed
        // permanent refusal into permission to repeat the same request.
        return Err(refusal.unwrap_or_else(|| StartFailure::retry(
            "The daemon isn't running this conversation any more, so there was nothing to rejoin, and nothing was started. Its saved conversation is kept; Reconnect continues it.",
        )));
    }
    if session.native_continuity.is_retained_actor() {
        return resume_retained(
            stream,
            codec,
            attach_request,
            proof,
            session,
            resumed_from,
            refusal.map(|failure| failure.message),
            resume_origin,
            wake,
            capabilities,
            standalone,
        );
    }
    if session.native_continuity.retains_provider() {
        let mut failure = refusal.unwrap_or_else(|| {
            StartFailure::retry("No authenticated native holder was available.")
        });
        failure.message = format!(
            "The saved native conversation could not be reattached. Its uncertain work was not restarted or resubmitted. {}",
            failure.message
        );
        return Err(failure);
    }
    if session.launch.provider == crate::agent::Provider::Claude && !retry_explicit_start {
        let mut failure = refusal.unwrap_or_else(|| {
            StartFailure::retry("No authenticated history attachment was available.")
        });
        failure.message = format!(
            "Saved Claude history could not be opened without starting a provider. Its exact conversation and draft are retained. {}",
            failure.message
        );
        return Err(failure);
    }
    if session.launch.session_id.is_none() {
        return Err(StartFailure::fresh(format!(
            "The daemon that was hosting this conversation is no longer running, and this card never recorded a conversation to resume. {}",
            refusal
                .map(|failure| failure.message)
                .unwrap_or_else(|| "No saved daemon proof was available either.".to_owned())
        )));
    }
    // The live daemon proved its identity during the handshake, so the start
    // carries that proof rather than the one this card saved before the
    // restart; the daemon validates it whenever it still holds a closed record
    // under this chat's id.
    session.proof = Some(proof.clone());
    let execution_environment = native_environment(&session, standalone, capabilities);
    Ok(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        execution_environment,
    })
}
pub(super) fn startup_request(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    request: ClientRequest,
) -> Result<ServerResponse, StartFailure> {
    let request_id = *next;
    *next += 1;
    codec
        .write(
            stream,
            &ClientEnvelope {
                version: codec.protocol(),
                request_id,
                proof: Some(proof.clone()),
                request,
            },
        )
        .map_err(|error| StartFailure::retry(error.to_string()))?;
    receive_start(stream, codec, request_id, Some(proof))
}

/// A linked daemon can speak this wire version without enforcing a saved
/// Antigravity policy. Check the connection that will actually start the
/// provider, keeping the saved recipe and any confirmed mode intact.
pub(super) fn require_antigravity_resume_policy(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    request: &ClientRequest,
) -> Result<(), StartFailure> {
    use crate::{
        agent::Provider,
        device_service::{Operation, Reply},
    };

    let (session, from_terminal) = match request {
        ClientRequest::ChatStart {
            session, source, ..
        } => (session, source.is_some()),
        ClientRequest::ChatStartInPane { session, .. } => (session, false),
        _ => return Ok(()),
    };
    if session.launch.provider != Provider::Antigravity {
        return Ok(());
    }
    // A terminal handoff replaces the client's recipe with the live worker's.
    // The old adapter rejects the review marker before a source-free start. A
    // bare --mode leaves tool approval at the account policy, and a saved
    // bypass recipe can have a newer, narrower permission record.
    if !from_terminal
        && (session.launch.session_id.is_none()
            || crate::agent::antigravity::terminal_permission_override(
                &session.launch.recipe.arguments,
            )
            .is_some())
    {
        return Ok(());
    }
    let response = startup_request(
        stream,
        codec,
        next,
        proof,
        ClientRequest::DeviceOperation {
            operation: Operation::AccountsRead,
        },
    )?;
    if let ServerResponse::DeviceOperation {
        reply: Reply::Accounts(accounts),
    } = response
        && accounts["supports_antigravity_resume_policy"].as_bool() == Some(true)
    {
        return Ok(());
    }
    Err(StartFailure::retry(
        "This device cannot preserve the Antigravity permission mode. Update cagents on the device and try again.",
    ))
}

pub(super) fn read_queue_before_direct_restart(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    session: &Session,
    wake: &dyn Fn(Wake),
) -> Result<(), StartFailure> {
    let expected = session.id;
    let mut request = |request| startup_request(stream, codec, next, proof, request);
    let first = match request(ClientRequest::ChatReadExitedQueue {
        source: session.clone(),
        execution: None,
    })? {
        ServerResponse::ChatExitedQueue { source, queued } if source == expected => queued,
        _ => return Err("The daemon did not answer the exact ended chat's queue".into()),
    };
    if let Some(first) = first {
        let queue = ipc::collect_exited_queue(expected, first, &mut request, || {
            StartFailure::retry("The daemon returned an invalid retired input queue")
        })?;
        wake(Wake::ExitedQueue(expected, queue.messages));
    }
    Ok(())
}

pub(super) fn resume_direct(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    next: &mut u64,
    proof: &HostSessionProof,
    source: &Session,
    wake: &dyn Fn(Wake),
    capabilities: Capabilities,
    standalone: bool,
) -> Result<ClientRequest, StartFailure> {
    if source.proof.as_ref() != Some(proof) {
        return Err(StartFailure::retry(
            "The daemon changed after stopping the conversation. Reopen it from Resume.",
        ));
    }
    read_queue_before_direct_restart(stream, codec, next, proof, source, wake)?;
    Ok(ClientRequest::ChatResumeDirect {
        source: source.clone(),
        execution_environment: native_environment(source, standalone, capabilities),
    })
}

pub(super) fn matches_direct_resume(
    source: &Session,
    attached: &Session,
    snapshot: &Snapshot,
) -> bool {
    source.id == attached.id
        && source.proof == attached.proof
        && (source.launch == attached.launch
            || (source.launch.provider.speaks_acp()
                && source.launch.session_id.is_none()
                && crate::chat::is_confirmed_identity_update(source, attached)))
        && source.terminal == attached.terminal
        && source.owned_codex_listener == attached.owned_codex_listener
        && attached.has_valid_native_continuity()
        && snapshot.session_id == attached.launch.session_id
}

pub(super) fn prepare_resume_request(
    source: Session,
    origin: Option<&ipc::PaneResumeOrigin>,
    with_queue: bool,
) -> ClientRequest {
    match origin {
        Some(origin) => ClientRequest::ChatPreparePaneResume {
            origin: Box::new(origin.clone()),
            source,
            with_queue,
        },
        None if with_queue => ClientRequest::ChatPrepareResumeWithQueue { source },
        None => ClientRequest::ChatPrepareResume { source },
    }
}

/// A retained Claude card whose helper no daemon hosts any more, typically
/// because an application update or crash outlived it.
///
/// Its conversation is still on disk, so the card asks the daemon for a
/// successor only after the old owner's exit is proved. The new allocation
/// never reuses the predecessor's census or resubmits its work. When the card
/// never learned its conversation ID, the daemon uses the confirmed history
/// or starts a conversation in place if the actor confirmed none.
pub(super) fn resume_retained(
    stream: &mut UnixStream,
    codec: &mut FrameCodec,
    attach_request: &mut u64,
    proof: &HostSessionProof,
    session: Session,
    resumed_from: &mut Option<Session>,
    refusal: Option<String>,
    origin: Option<&ipc::PaneResumeOrigin>,
    wake: &dyn Fn(Wake),
    capabilities: Capabilities,
    standalone: bool,
) -> Result<ClientRequest, StartFailure> {
    // An unnamed card also goes to the daemon: only its retirement evidence
    // proves which conversation, if any, the ended actor confirmed. A provider
    // can write a transcript before it reports the conversation ID, so the card
    // never infers a draft from the missing ID itself.
    let mut request = |request| startup_request(stream, codec, attach_request, proof, request);
    let prepared = match request(prepare_resume_request(session.clone(), origin, true)) {
        Ok(ServerResponse::ChatResumePreparedWithQueue {
            source,
            queued,
            prepared,
        }) if source == session.id => {
            if let Some(first) = queued {
                let queued = ipc::collect_exited_queue(source, first, &mut request, || {
                    StartFailure::retry("The daemon returned an invalid retired input queue")
                })?;
                wake(Wake::ExitedQueue(source, queued.messages));
            }
            prepared.map_err(start_failure)
        }
        Ok(_) => return Err("The daemon did not answer the saved conversation's resume".into()),
        Err(failure) => Err(failure),
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(mut failure) => {
            // Its reason says what may still run, and what to do.
            if matches!(
                failure.recovery,
                crate::chat::Recovery::RecheckOwner | crate::chat::Recovery::AfterRestart
            ) {
                return Err(failure);
            }
            // "Yet" only where a later attempt can succeed.
            failure.message = format!(
                "{NOT_REOPENED}{}, so nothing was restarted or resent. {}",
                if failure.recovery == crate::chat::Recovery::Blocked {
                    ""
                } else {
                    " yet"
                },
                failure.message
            );
            return Err(failure);
        }
    };
    if prepared == session {
        // The daemon still sees an owner for this allocation. It is restored,
        // never replaced, so the card waits for that owner rather than racing
        // it. When no daemon can take that owner over, closing the pane is
        // the way out: it stops the helper and keeps the saved conversation.
        return Err(StartFailure::retry(format!(
            "An earlier process still holds this conversation, so nothing was started in its place. {} If retrying does not reconnect it, close this pane to end that process; the conversation stays saved and reopens from Resume.",
            refusal.unwrap_or_else(|| "Retry once it has finished closing.".to_owned())
        )));
    }
    if !crate::chat::is_retained_resume_successor(&session, &prepared) {
        return Err("The daemon's resume changed the saved conversation".into());
    }
    *resumed_from = Some(session);
    let execution_environment = native_environment(&prepared, standalone, capabilities);
    Ok(ClientRequest::ChatStart {
        session: prepared,
        source: None,
        terminate_source: false,
        execution_environment,
    })
}
