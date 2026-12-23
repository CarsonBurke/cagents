use std::{
    io::{self, Read},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    sync::{Arc, TryLockError},
    thread,
    time::{Duration, Instant},
};

use crate::{
    model::{HostSessionProof, TerminalId},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, FrameError, LIST_PAGE_BYTES,
        MAX_CLIENT_FRAME_BYTES, MAX_FRAME_BYTES, MAX_INPUT_BYTES, MAX_RESUME_TERMINALS,
        PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ResumeCursor, SHUTDOWN_VERSION,
        ServerEnvelope, ServerEnvelopeRef, ServerMessage, ServerResponse, ShutdownOperation,
        ShutdownOutcome, TerminalDescriptor, TerminalScroll, TerminalSnapshot, TerminalVisibility,
        WireTerminalEvent,
        capabilities::{Capabilities, Capability, Hello, read_hello},
        named::Frame as RequestFrame,
        validate_proof,
    },
};

use super::{
    control_gate::{self, ControlGate, Exclusive, Shared, WaitFailure},
    delivery::DeliveryQueue,
    state::{
        ClientId, DescriptorProjection, HostState, SharedHost, resolve_current_transcript,
        send_error, spawn_terminal,
    },
};

pub(super) mod older_clients;
use older_clients::{is_cli_peer, older_client};

mod dispatch;
use dispatch::process_admitted_request;
mod named;
mod project_sessions;
pub(in crate::host) use project_sessions::{close_worktree_sessions, worktree_sessions};
#[cfg(any(test, feature = "development"))]
mod reply_fixture;
#[cfg(feature = "development")]
pub(super) use reply_fixture::refuse_chat_cache_read;
mod terminal_recovery;
mod terminal_retained_close;

#[cfg(test)]
mod automation_authority_tests;
#[cfg(test)]
mod chat_activity_tests;
#[cfg(test)]
mod command_tests;
#[cfg(test)]
mod control_admission_tests;
#[cfg(test)]
mod device_request_tests;
#[cfg(all(test, target_os = "linux"))]
mod explicit_authority_server_tests;
#[cfg(test)]
mod retired_channel_work_tests;
#[cfg(test)]
mod workspace_progress_tests;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
struct HandshakeReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Instant,
}

impl Read for HandshakeReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let timeout = remaining_handshake_timeout(self.deadline, Instant::now())?;
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.read(buffer)
    }
}

fn read_handshake_frame(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<Option<Hello<ClientEnvelope>>, FrameError> {
    read_hello(
        &mut HandshakeReader { stream, deadline },
        MAX_CLIENT_FRAME_BYTES,
    )
}

fn remaining_handshake_timeout(deadline: Instant, now: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
        .map(|remaining| remaining.max(Duration::from_millis(1)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "IPC handshake deadline elapsed"))
}

/// A registered client. Dropping it unregisters the client and lets its
/// writer drain and close the socket.
///
/// This runs when the client's thread unwinds too. Otherwise a panic would
/// leave the client subscribed with its writer holding the socket open, so the
/// peer would wait on a connection that looks alive and never answers.
struct Registration {
    host: SharedHost,
    client_id: ClientId,
    delivery: Arc<DeliveryQueue>,
}

impl Registration {
    fn new(host: SharedHost, client_id: ClientId) -> Self {
        let delivery = host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .register_client(client_id);
        Self {
            host,
            client_id,
            delivery,
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        disconnect_client(&self.host, self.client_id);
        self.delivery.close_after_drain();
    }
}

/// Keep a startup or checked Close reply queueable until its handler
/// returns and the connection enqueues the result. The normal delivery drain
/// finishes the writer before the daemon exits.
struct CustodyReply {
    host: SharedHost,
    client_id: ClientId,
}
impl CustodyReply {
    fn new(host: &SharedHost, client_id: ClientId) -> Result<Self, ProtocolError> {
        host.lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin_custody_reply(client_id)?;
        Ok(Self {
            host: Arc::clone(host),
            client_id,
        })
    }
}
impl Drop for CustodyReply {
    fn drop(&mut self) {
        self.host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finish_custody_reply(self.client_id);
    }
}

#[derive(Debug)]
pub(in crate::host) enum WireFailure {
    Refused(ProtocolError),
    Abandoned,
}

impl From<ProtocolError> for WireFailure {
    fn from(error: ProtocolError) -> Self {
        Self::Refused(error)
    }
}

impl From<WaitFailure> for WireFailure {
    fn from(failure: WaitFailure) -> Self {
        match failure {
            WaitFailure::Busy => control_gate::busy().into(),
            WaitFailure::Abandoned => Self::Abandoned,
        }
    }
}

impl From<crate::agent_execution::AcceptanceError> for WireFailure {
    fn from(error: crate::agent_execution::AcceptanceError) -> Self {
        agent_acceptance_refusal(error).into()
    }
}

pub(in crate::host) fn agent_acceptance_refusal(
    error: crate::agent_execution::AcceptanceError,
) -> ProtocolError {
    use crate::agent_execution::AcceptanceError;
    match error {
        AcceptanceError::Invalid(message) => {
            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
        }
        AcceptanceError::StoreBusy(message) => {
            ProtocolError::new(ProtocolErrorCode::StoreBusy, message, true)
        }
        AcceptanceError::UpdateInProgress => ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            error.to_string(),
            true,
        ),
        AcceptanceError::MailboxFull(message) => {
            ProtocolError::new(ProtocolErrorCode::QueueFull, message, true)
        }
        // Its sentence carries the counts and holders which the CLI reads.
        AcceptanceError::LimitReached(refusal) => {
            ProtocolError::new(ProtocolErrorCode::QueueFull, refusal.to_string(), true)
        }
    }
}

impl WireFailure {
    fn reply(self) -> ProtocolError {
        match self {
            Self::Refused(error) => error,
            Self::Abandoned => control_gate::withdrawn(),
        }
    }
}

pub(crate) fn serve(stream: UnixStream, client_id: ClientId, host: SharedHost) {
    serve_connection(
        stream,
        client_id,
        host,
        |host, client, request, stream, transcript| {
            answer_wire_request(host, client, request, Some(stream), transcript)
        },
    );
}

/// Lifecycle parks without a timer, so a request that removes a retention
/// exclusion (final Detach, handoff commit, failed startup, unpinned pane) must
/// wake it. Only terminal data and read traffic is exempt: a request missing
/// here costs one maintenance pass, while the reverse would strand a worker.
/// Startup reservations can also drop off the request path, so they wake too.
fn may_release_retention(request: &ClientRequest) -> bool {
    !matches!(
        request,
        ClientRequest::List
            | ClientRequest::ListPage { .. }
            | ClientRequest::ReadTerminalLineage { .. }
            | ClientRequest::ReserveTerminalIds
            | ClientRequest::Browser(crate::browser_agent::Request::List)
            | ClientRequest::ListResidentTerminals
            | ClientRequest::Input { .. }
            | ClientRequest::Key { .. }
            | ClientRequest::Mouse { .. }
            | ClientRequest::Focus { .. }
            | ClientRequest::Scroll { .. }
            | ClientRequest::Resize { .. }
            | ClientRequest::Paste { .. }
            | ClientRequest::SetVisibility { .. }
            | ClientRequest::Snapshot { .. }
            | ClientRequest::AcknowledgeRedraw { .. }
            | ClientRequest::TerminalAcknowledge { .. }
            | ClientRequest::SearchTerminal { .. }
            | ClientRequest::CopyTerminalSelection { .. }
            | ClientRequest::ChatCommand { .. }
            | ClientRequest::ChatDeliver { .. }
            | ClientRequest::ChatVisibility { .. }
            | ClientRequest::ChatHoldsFollowups { .. }
            | ClientRequest::ChatRead { .. }
            | ClientRequest::ChatAcknowledge { .. }
            | ClientRequest::ChatList
            | ClientRequest::ReadChatClose { .. }
            | ClientRequest::ChatListPage { .. }
            | ClientRequest::VerifyChatTerminalHandoff { .. }
            | ClientRequest::ChatReadExitedQueuePage { .. }
            | ClientRequest::ChatReadExitedQueue { .. }
            | ClientRequest::ChatReadRetiredQueueAttestation { .. }
            | ClientRequest::ReadWorkspaceModel
            | ClientRequest::ReadWorkspaceView { .. }
            | ClientRequest::ReadWorkspaceSnapshot
            | ClientRequest::ReadWorkspaceMetadata { .. }
            | ClientRequest::ReadTerminalRemovalBasis { .. }
            | ClientRequest::ReadCapturedTerminalRemovalBasis { .. }
            | ClientRequest::ReadNotifications
            | ClientRequest::WatchMobile { .. }
            | ClientRequest::RegisterMobileBridge(_)
            | ClientRequest::ReadMobileBridges { .. }
            | ClientRequest::WatchDeviceStats
            | ClientRequest::ProviderStatus
            | ClientRequest::DaemonStatus
    )
}

/// Whether the peer process runs the `cagents` CLI, the only client this
/// daemon serves at an older protocol.
fn peer_runs_cli(pid: u32) -> bool {
    crate::process::program_of(pid)
        .is_ok_and(|(executable, command_line)| is_cli_peer(&executable, &command_line))
}

#[cfg(test)]
fn serve_with<R: Into<Answer>>(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    handle: fn(&SharedHost, ClientId, ClientRequest) -> Result<RequestOutcome<R>, ProtocolError>,
) {
    serve_connection(stream, client_id, host, |host, client, request, _, _| {
        handle(host, client, request).map_err(WireFailure::from)
    });
}

fn serve_connection<R: Into<Answer>>(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    handle: impl Fn(
        &SharedHost,
        ClientId,
        ClientRequest,
        &UnixStream,
        Option<&std::path::Path>,
    ) -> Result<RequestOutcome<R>, WireFailure>,
) {
    serve_connection_inner(
        stream,
        client_id,
        host,
        handle,
        #[cfg(test)]
        |_| false,
    );
}

/// Serve a stream owned by an in-process unit test's private fixture. The
/// kernel peer must be the test process itself to act as the synthetic user.
#[cfg(test)]
pub(super) fn serve_fixture_user(stream: UnixStream, client_id: ClientId, host: SharedHost) {
    serve_with_fixture_user(stream, client_id, host, |peer| {
        peer.pid == std::process::id()
    });
}

#[cfg(test)]
pub(super) fn serve_with_fixture_user(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    fixture_user: impl Fn(crate::daemon::PeerCredentials) -> bool,
) {
    serve_connection_inner(
        stream,
        client_id,
        host,
        |host, client, request, reader, transcript| {
            answer_wire_request(host, client, request, Some(reader), transcript)
        },
        fixture_user,
    );
}

fn serve_connection_inner<R: Into<Answer>>(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    handle: impl Fn(
        &SharedHost,
        ClientId,
        ClientRequest,
        &UnixStream,
        Option<&std::path::Path>,
    ) -> Result<RequestOutcome<R>, WireFailure>,
    #[cfg(test)] fixture_user: impl Fn(crate::daemon::PeerCredentials) -> bool,
) {
    let registration = Registration::new(Arc::clone(&host), client_id);
    let delivery = Arc::clone(&registration.delivery);
    let Ok(writer_stream) = stream.try_clone() else {
        return;
    };
    if writer_stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .is_err()
    {
        return;
    }
    let writer_delivery = Arc::clone(&delivery);
    let writer = match thread::Builder::new()
        .name(format!("cagentsd-writer-{client_id}"))
        .spawn(move || writer_loop(writer_stream, writer_delivery))
    {
        Ok(writer) => writer,
        Err(_) => {
            delivery.abort("the client writer thread could not be started");
            return;
        }
    };

    let mut reader = stream;
    let handshake_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut codec = FrameCodec::new(MAX_CLIENT_FRAME_BYTES);
    let mut connected = false;
    // The first frame's version is the connection's: this protocol's, or an
    // older one this daemon still serves to the CLI of a chat carried across
    // an update. Any other older client is refused as before.
    let mut protocol = None;
    let mut older = None;
    let mut negotiated = Capabilities::default();
    let mut person_shell = false;
    let mut pending_transcript = None;
    #[cfg(feature = "development")]
    let mut fixture_peer = None;
    loop {
        let (envelope, offer, expected_device) = if connected {
            // An older CLI's requests are read as it encoded them; see
            // `REQUEST_FIELDS_DECODED_WITHOUT`.
            let frame =
                crate::terminal_ipc::decoding_from(protocol.unwrap_or(PROTOCOL_VERSION), || {
                    codec.read_decoding(&mut reader, RequestFrame::decode)
                });
            match frame {
                Ok(Some(RequestFrame::Baseline(envelope))) => (envelope, Ok(None), None),
                Ok(Some(RequestFrame::Named(frame))) => {
                    if !named::serve(
                        &host,
                        client_id,
                        &reader,
                        &delivery,
                        frame,
                        negotiated,
                        &mut pending_transcript,
                    ) {
                        break;
                    }
                    continue;
                }
                _ => break,
            }
        } else {
            let Ok(Some(Hello {
                envelope,
                capabilities,
                device_id,
            })) = read_handshake_frame(&mut reader, handshake_deadline)
            else {
                break;
            };
            (envelope, capabilities, device_id)
        };
        if protocol.is_none() {
            // After the first frame, Darwin's peer PID names the process that
            // actually used the socket. Keep the connection's restriction
            // through every subsequent request, even if its peer reparents.
            let peer = crate::daemon::peer_credentials(&reader)
                .ok()
                .filter(|peer| peer.uid == crate::daemon::current_uid() && peer.pid > 0);
            let mut requires_session_authority = peer.is_none_or(|peer| {
                #[cfg(test)]
                if fixture_user(peer) {
                    return false;
                }
                crate::daemon::peer_requires_session_authority(&reader, peer)
            });
            // A process in one of the daemon's terminals is the person's
            // when they typed it in a shell they opened, with no agent CLI
            // between: it acts for them, as in a terminal outside cagents.
            let presenter = peer
                .filter(|_| requires_session_authority)
                .and_then(|peer| super::agent_execution::presenter::observe(&host, &reader, peer));
            person_shell = presenter.as_ref().is_some_and(|presenter| presenter.person);
            if person_shell {
                requires_session_authority = false;
            }
            let pid = peer.map(|peer| peer.pid);
            let confinement =
                peer.map(|peer| crate::daemon::socket_peer_confinement(&reader, peer));
            let unconfined = match confinement {
                Some(crate::daemon::Confinement::Unconfined) => true,
                Some(crate::daemon::Confinement::Confined(reason)) => {
                    if requires_session_authority {
                        tracing::debug!(client_id, pid, ?reason, "peer classified as confined");
                    }
                    false
                }
                None => false,
            };
            #[cfg(feature = "development")]
            {
                fixture_peer = pid;
            }
            if host.watchers().contains_client(client_id) {
                host.client_standing().record_peer(
                    client_id,
                    pid,
                    requires_session_authority,
                    unconfined,
                    presenter,
                );
            }
            older = older_client(envelope.version).filter(|_| pid.is_some_and(peer_runs_cli));
            if let Some(client) = older {
                delivery.speak_older(client);
            }
            if older.is_some() || envelope.version == PROTOCOL_VERSION {
                protocol = Some(envelope.version);
            }
        }
        if protocol != Some(envelope.version) {
            let expected = protocol.unwrap_or(PROTOCOL_VERSION);
            let error = ProtocolError::new(
                ProtocolErrorCode::UnsupportedVersion,
                format!(
                    "protocol version {} is unsupported; expected {expected}",
                    envelope.version
                ),
                false,
            );
            let _ = push_error(&delivery, &host, envelope.request_id, error);
            break;
        }
        if let Some(client) = older
            && !client.admits_request(&envelope.request)
        {
            let _ = push_error(&delivery, &host, envelope.request_id, client.refusal());
            continue;
        }

        if !connected {
            let ClientRequest::Connect {
                expected_host,
                resume,
            } = envelope.request
            else {
                let error = ProtocolError::new(
                    ProtocolErrorCode::HandshakeRequired,
                    "connect must be the first request on a client stream",
                    false,
                );
                let _ = push_error(&delivery, &host, envelope.request_id, error);
                break;
            };
            if resume.len() > MAX_RESUME_TERMINALS {
                let error = ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!(
                        "connect resume list exceeds the {MAX_RESUME_TERMINALS}-terminal limit"
                    ),
                    false,
                );
                let _ = push_error(&delivery, &host, envelope.request_id, error);
                break;
            }
            // Resume continues to negotiate only identity, when explicitly offered.
            let identity = Capabilities::only(Capability::DeviceIdentity);
            let capabilities = if older.is_none() && resume.is_empty() {
                let Ok(offer) = offer else {
                    let _ = push_error(
                        &delivery,
                        &host,
                        envelope.request_id,
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "invalid capability offer",
                            false,
                        ),
                    );
                    break;
                };
                offer.map(|offer| Capabilities::supported().intersect(offer))
            } else if older.is_none() {
                offer
                    .ok()
                    .flatten()
                    .filter(|offer| offer.contains(Capability::DeviceIdentity))
                    .map(|_| identity)
            } else {
                None
            };
            let device_id = capabilities
                .filter(|capabilities| capabilities.contains(Capability::DeviceIdentity))
                .and_then(|_| host.device_id());
            if let Some(expected) = expected_device
                && device_id != Some(expected)
            {
                let detail = device_id.map_or_else(
                    || format!("The daemon did not report the saved device ID {expected}. Check where the SSH alias points and update that daemon before reconnecting."),
                    |actual| format!("The daemon reported device ID {actual}, but the saved ID is {expected}. Check where the SSH alias points. Use a new device name to connect to a different daemon."),
                );
                let error = ProtocolError::new(ProtocolErrorCode::PermissionDenied, detail, false);
                let _ = push_error(&delivery, &host, envelope.request_id, error);
                break;
            }
            let answer = capabilities.map(|capabilities| {
                let capabilities = if device_id.is_some() {
                    capabilities
                } else {
                    capabilities.without(Capability::DeviceIdentity)
                };
                let capabilities = if person_shell {
                    capabilities
                } else {
                    capabilities.without(Capability::PersonStanding)
                };
                (capabilities, device_id)
            });
            let proof = current_proof(&host);
            if let Some(expected) = expected_host.as_ref()
                && let Err(error) = validate_proof(Some(expected), &proof)
            {
                let _ = push_error(&delivery, &host, envelope.request_id, error);
                break;
            }
            if reader.set_read_timeout(None).is_err() {
                break;
            }
            connected = true;
            let hold = (!resume.is_empty()).then(|| delivery.replay_hold());
            let (resumed, replay) = match prepare_resume(
                &host,
                client_id,
                resume,
                &proof,
                envelope.request_id,
                envelope.version,
                answer,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = push_error(&delivery, &host, envelope.request_id, error);
                    break;
                }
            };
            let response = ServerResponse::Connected {
                proof: proof.clone(),
                resumed,
            };
            if delivery
                .push(
                    super::delivery::Outbound::response(
                        &proof,
                        envelope.request_id,
                        response.into(),
                    )
                    .with_hello(answer),
                )
                .is_err()
            {
                break;
            }
            negotiated = answer
                .map(|(capabilities, _)| capabilities)
                .unwrap_or_default();
            for message in replay {
                let message = ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: proof.clone(),
                    message,
                };
                let queued = match &hold {
                    Some(hold) => hold.push(message),
                    None => delivery.push(message),
                };
                if queued.is_err() {
                    break;
                }
            }
            continue;
        }

        if let Err(error) = validate_proof(envelope.proof.as_ref(), &current_proof(&host)) {
            let _ = push_error(&delivery, &host, envelope.request_id, error);
            break;
        }

        let request_id = envelope.request_id;
        // A request that panics has released every guard it held by the time
        // it is caught here, so it costs its sender one failed request rather
        // than the connection. The panic hook has already recorded it.
        let mut request = envelope.request;
        if let Some(authority) = request.authority_mut()
            && let Some(presenter) = host.client_standing().presenter(client_id)
        {
            authority.presented_by(presenter);
        }
        let releases_retention = may_release_retention(&request);
        #[cfg(feature = "development")]
        let manual_run = matches!(
            request,
            ClientRequest::Automation {
                operation: crate::automations::Request::RunNow { .. },
                ..
            }
        );
        let hold = matches!(request, ClientRequest::Attach { .. }).then(|| delivery.replay_hold());
        // Register even before ordinary exit starts: its writer can enter
        // after process_request releases control, before this reply is queued.
        // Retrying shutdown can also let the worker finish before the stop reply.
        // The final HostMutex seal closes acquisition before any handler effect.
        let _custody_reply = if exit_retry_request(&request)
            || matches!(
                &request,
                ClientRequest::ChatStart { .. }
                    | ClientRequest::ChatStartInPane { .. }
                    | ClientRequest::ChatStartSelected { .. }
                    | ClientRequest::ChatResumeDirect { .. }
                    | ClientRequest::CloseTerminalChecked { .. }
                    | ClientRequest::CloseTerminalSource { .. }
                    | ClientRequest::ReleaseCompletedTerminal { .. }
                    | ClientRequest::AbandonExitedTerminal { .. }
                    | ClientRequest::ShutdownTerminal { .. }
                    | ClientRequest::ChatClose { .. }
                    | ClientRequest::ChatCloseRetained { .. }
                    | ClientRequest::DeviceOperation {
                        operation: crate::device_service::Operation::CloseSessions(_)
                            | crate::device_service::Operation::CloseTerminalRetained(_)
                            | crate::device_service::Operation::Git {
                                operation:
                                    crate::device_service::GitOperation::CloseAndRemoveWorktree { .. },
                                ..
                            },
                    }
                    | ClientRequest::Agent {
                        operation: crate::agent_execution::Operation::Close(_)
                            | crate::agent_execution::Operation::CloseInterrupted { .. },
                        ..
                    }
            )
            || matches!(
                &request,
                ClientRequest::ChatLostProcesses { end, .. } if !end.is_empty()
            ) {
            match CustodyReply::new(&host, client_id) {
                Ok(reply) => Some(reply),
                Err(error) => {
                    let _ = push_error(&delivery, &host, envelope.request_id, error);
                    break;
                }
            }
        } else {
            None
        };
        let transcript = pending_transcript
            .as_ref()
            .and_then(|recording| recording.for_request(&request));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handle(&host, client_id, request, &reader, transcript)
        }))
        .unwrap_or_else(|_| {
            Err(ProtocolError::new(
                ProtocolErrorCode::Internal,
                "the daemon failed while handling this request",
                false,
            )
            .into())
        });
        if releases_retention {
            crate::daemon::wake();
        }
        match outcome {
            Ok((response, extras, shutdown)) => {
                #[cfg(feature = "development")]
                if manual_run && fixture_peer.is_some_and(reply_fixture::drop_run_now_reply) {
                    // The accepted run is durable. End only this client's
                    // stream before its acknowledgement is queued.
                    break;
                }
                let response = match response.into() {
                    Answer::Now(response) => response,
                    Answer::Later(unanswered) => {
                        answer_later(&host, client_id, &delivery, request_id, unanswered);
                        continue;
                    }
                };
                let proof = current_proof(&host);
                let response = match response {
                    crate::terminal_ipc::PreparedResponse::Decoded(
                        ServerResponse::ChatListed { sessions },
                    ) => match super::chat::inventory::reply(
                        &host,
                        client_id,
                        envelope.version,
                        &proof,
                        request_id,
                        sessions,
                    ) {
                        Ok(response) => response.into(),
                        Err(error) => {
                            if push_error(&delivery, &host, request_id, error).is_err() {
                                break;
                            }
                            continue;
                        }
                    },
                    response => response,
                };
                let response_failed =
                    push_response(&delivery, &proof, request_id, response).is_err();
                if shutdown {
                    host.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .request_shutdown();
                    crate::daemon::wake();
                }
                if response_failed {
                    break;
                }
                for message in extras {
                    let message = ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: None,
                        proof: proof.clone(),
                        message,
                    };
                    let queued = match &hold {
                        Some(hold) => hold.push(message),
                        None => delivery.push(message),
                    };
                    if queued.is_err() {
                        break;
                    }
                }
            }
            Err(failure) => {
                let abandoned = matches!(failure, WireFailure::Abandoned);
                let queued = push_error(&delivery, &host, request_id, failure.reply());
                // A write-half close can still receive the refusal. Once
                // abandoned, no more requests on this connection may run.
                if abandoned || queued.is_err() {
                    break;
                }
            }
        }
    }

    drop(registration);
    let _ = writer.join();
}

pub(super) fn control_gate(host: &SharedHost) -> Arc<ControlGate> {
    // Never wait for admission while holding HostState: admitted operations
    // need to reacquire it after synchronous provider/PTY work.
    Arc::clone(host.control_gate())
}

pub(super) fn ensure_control_open(host: &SharedHost) -> Result<(), ProtocolError> {
    if host.shutting_down() {
        return Err(ProtocolError::daemon_shutdown_committed());
    }
    Ok(())
}

/// These requests observe host state under its mutex or authenticate their
/// own connection. Neither needs to retain admission across shutdown.
fn exit_inspection_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::BuildInfo
            | ClientRequest::StartupState
            | ClientRequest::DaemonStatus
            | ClientRequest::List
            | ClientRequest::ListPage { .. }
            | ClientRequest::ReadTerminalLineage { .. }
            | ClientRequest::ListResidentTerminals
            | ClientRequest::Authenticate { .. }
    )
}

fn exit_retry_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::Shutdown
            | ClientRequest::ShutdownV1 {
                version: SHUTDOWN_VERSION,
                operation: ShutdownOperation::Stop { .. },
            }
    )
}

fn chat_startup_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::ChatStart { .. }
            | ClientRequest::ChatResumeDirect { .. }
            | ClientRequest::ChatStartSelected { .. }
            | ClientRequest::ChatAttach { .. }
            | ClientRequest::ChatList
            | ClientRequest::ChatListPage { .. }
            | ClientRequest::ResolveUpgradeChat { .. }
            | ClientRequest::ChatPrepareResume { .. }
            | ClientRequest::ChatPrepareResumeWithQueue { .. }
            | ClientRequest::ChatPreparePaneResume { .. }
            | ClientRequest::ChatReplaceLocalDraft { .. }
            | ClientRequest::ChatReadExitedQueuePage { .. }
            | ClientRequest::ChatReadExitedQueue { .. }
            | ClientRequest::ChatReadRetiredQueueAttestation { .. }
    )
}

fn ensure_request_open(host: &SharedHost, request: &ClientRequest) -> Result<(), ProtocolError> {
    ensure_open(host, Some(request))
}

/// What shutdown admits: `request` names the baseline request, and `None` a
/// named operation, which no shutdown exemption names.
pub(super) fn ensure_open(
    host: &SharedHost,
    request: Option<&ClientRequest>,
) -> Result<(), ProtocolError> {
    let lifecycle = host.lifecycle().snapshot();
    if !lifecycle.shutting_down()
        || (lifecycle.ordinary_exit_admitted() && request.is_some_and(exit_inspection_request))
    {
        return Ok(());
    }
    if !lifecycle.ordinary_exit_cleanup_pending() {
        let mut failure = ProtocolError::daemon_shutdown_committed();
        // This refused startup admitted no provider work. The same card may
        // reconnect after shutdown finishes.
        failure.retryable = request.is_some_and(chat_startup_request);
        return Err(failure);
    }
    if matches!(
        request,
        Some(
            ClientRequest::Attach { .. }
                | ClientRequest::Detach { .. }
                | ClientRequest::Snapshot { .. }
                | ClientRequest::TerminalAcknowledge { .. }
                | ClientRequest::AcknowledgeRedraw { .. }
                | ClientRequest::WatchTerminals
                | ClientRequest::ShutdownTerminal { .. }
                | ClientRequest::CloseTerminalChecked { .. }
                | ClientRequest::CloseTerminalSource { .. }
                | ClientRequest::AbandonExitedTerminal { .. }
        )
    ) || (lifecycle.ordinary_exit_cleanup_failed() && request.is_some_and(exit_retry_request))
    {
        return Ok(());
    }
    if let Some(ClientRequest::ShutdownV1 { version, .. }) = request
        && *version != SHUTDOWN_VERSION
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::UnsupportedVersion,
            format!("shutdown version {version} is unsupported; expected {SHUTDOWN_VERSION}"),
            false,
        ));
    }
    const DRAINING: &str =
        "The daemon is already shutting down. It is waiting for its session processes to exit.";
    // The CLI qualifies this command for the selected device. Other requests
    // can come from remote native panes that would show a local command.
    let message = if matches!(
        request,
        Some(ClientRequest::Shutdown | ClientRequest::ShutdownV1 { .. })
    ) {
        format!("{DRAINING} Run `cagents daemon status` to check progress.")
    } else {
        DRAINING.to_owned()
    };
    Err(ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        message,
        request.is_some_and(chat_startup_request),
    ))
}

fn disconnect_client(host: &SharedHost, client_id: ClientId) {
    {
        let gate = control_gate(host);
        let control = gate.shared_or_exit();
        let (handles, held_followups) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            if control.is_none()
                || (state.shutting_down() && !state.ordinary_exit_cleanup_pending())
            {
                // Shutdown owns the remaining session state. Removing delivery is
                // safe, but unregistering would enqueue visibility/redraw effects
                // after the upgrade's terminal snapshots have been committed.
                state.forget_client_delivery(client_id);
                (Vec::new(), false)
            } else {
                let held_followups = state.held_followups.has_client(client_id);
                (state.unregister_client(client_id), held_followups)
            }
        };
        // Clear a disconnected GUI's outstanding redraw edge outside HostState.
        for handle in handles {
            handle.acknowledge_redraw(handle.generation());
        }
        // Messages waiting behind the follow-ups it held need not wait on it.
        if held_followups {
            super::agent_execution::mailbox::wake(host);
        }
    }
    // Outside the control gate: unwatching waits for a board being assembled,
    // which must not hold up a writer waiting at the gate.
    host.device_stats().unwatch(client_id);
    let work = host.services().work();
    crate::device_service::image_upload::forget_connection(client_id);
    crate::device_service::file_upload::forget_connection(client_id);
    crate::device_service::file_download::forget_connection(client_id);
    crate::device_service::editor_save::forget_connection(client_id);
    if let Some(work) = work {
        work.unwatch(client_id);
        work.unwatch_conversation(client_id);
    }
}

/// What a connection answers a request with.
// Never stored: the connection unpacks each at once, so boxing would only add
// an allocation.
#[allow(clippy::large_enum_variant)]
pub(in crate::host) enum Answer {
    Now(crate::terminal_ipc::PreparedResponse),
    /// A message its provider answers later, while the connection takes its
    /// next requests.
    Later(super::chat::Unanswered),
}

impl From<crate::terminal_ipc::PreparedResponse> for Answer {
    fn from(response: crate::terminal_ipc::PreparedResponse) -> Self {
        Self::Now(response)
    }
}

impl From<ServerResponse> for Answer {
    fn from(response: ServerResponse) -> Self {
        Self::Now(response.into())
    }
}

impl From<super::chat::Begun> for Answer {
    fn from(begun: super::chat::Begun) -> Self {
        match begun {
            super::chat::Begun::Done(response) => response.into(),
            super::chat::Begun::Unanswered(unanswered) => Self::Later(unanswered),
        }
    }
}

type RequestOutcome<R = ServerResponse> = (R, Vec<ServerMessage>, bool);

/// Startup recovery's hold admits only what touches none of its originals;
/// see [`super::recovery_admission`].
fn ensure_startup_recovery_request(
    host: &SharedHost,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    super::recovery_admission::admit(host, request)
}

/// The encoded `Listed` reply a frame still holds with room for its envelope.
pub(super) const LIST_REPLY_LIMIT: usize = MAX_FRAME_BYTES - 64 * 1024;

/// The whole inventory as one `Listed` reply, which only an older CLI still
/// asks for, or a refusal once it passes `limit`: past a frame, the writer
/// would drop the connection without a word.
fn listed_in_one_reply(
    terminals: Vec<TerminalDescriptor>,
    limit: usize,
) -> Result<ServerResponse, ProtocolError> {
    let response = ServerResponse::Listed { terminals };
    match postcard::experimental::serialized_size(&response) {
        Ok(size) if size <= limit => Ok(response),
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "The terminal inventory is too large to list in one reply; update cagents to list it",
            false,
        )),
    }
}

/// The resident terminals as one reply, or a refusal once it passes `limit`,
/// which no real daemon reaches: an identity encodes in 17 bytes and a
/// transcript path in a few hundred.
fn resident_in_one_reply(
    response: ServerResponse,
    limit: usize,
) -> Result<ServerResponse, ProtocolError> {
    match postcard::experimental::serialized_size(&response) {
        Ok(size) if size <= limit => Ok(response),
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "This daemon holds too many terminals to name them in one reply",
            false,
        )),
    }
}

fn ensure_terminal_close_open(host: &SharedHost) -> Result<(), ProtocolError> {
    if host.lifecycle().snapshot().terminal_close_admission_open() {
        return Ok(());
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        "Daemon exit has sealed terminal cleanup admission",
        false,
    ))
}

fn retention_pin_generation(
    host: &SharedHost,
    terminal: crate::model::TerminalId,
) -> Result<Option<String>, String> {
    super::agent_execution::registry(host).and_then(|registry| {
        registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retention_pin_generation(terminal)
    })
}

/// Capture the exact native pair before stopping the PTY. Re-resolving only
/// its durable ID after a wait could close a replacement conversation.
fn terminal_close_pair(
    host: &SharedHost,
    terminal: crate::model::TerminalId,
    expected: &crate::terminal::TerminalHandle,
) -> Result<Option<crate::chat::runtime::Handle>, ProtocolError> {
    super::chat::preflight_for_terminal_close(host, terminal, expected)?;
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !state
        .terminals
        .get(&terminal)
        .is_some_and(|record| record.handle.same_worker(expected))
    {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "The terminal changed before close; its current owner was retained",
            true,
        ));
    }
    state
        .chats
        .get(&terminal)
        .filter(|record| {
            (record.session().launch.provider == crate::agent::Provider::Codex
                || record.owns_execution_console())
                && record
                    .session()
                    .terminal
                    .as_ref()
                    .is_some_and(|source| source.id == terminal)
        })
        .map(|record| {
            if !record
                .paired_terminal
                .as_ref()
                .is_some_and(|handle| handle.same_worker(expected))
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The terminal worker no longer belongs to this provider pairing",
                    true,
                ));
            }
            Ok(record.handle())
        })
        .transpose()
}

struct TerminalCloseRetirement {
    terminal: crate::model::TerminalId,
    handle: crate::terminal::TerminalHandle,
    source: crate::model::TerminalSession,
    proof: Arc<HostSessionProof>,
    generation: Result<Option<String>, String>,
    ticket: uuid::Uuid,
    deadline: Instant,
    _interrupted: ExplicitCloseGuard,
    previous: Option<super::state::Retirement>,
}

struct ExplicitCloseGuard {
    host: std::sync::Weak<super::state::HostLock>,
    terminal: crate::model::TerminalId,
    ticket: uuid::Uuid,
}

impl Drop for ExplicitCloseGuard {
    fn drop(&mut self) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let changed = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let interrupted = state
                .terminal_retirements
                .mutate(&self.terminal, |entry| {
                    if entry.ticket == self.ticket
                        && entry.explicit_close
                        && entry.failure.is_none()
                    {
                        entry.failure = Some("Explicit close was interrupted before cleanup could be confirmed; retry the retained result".into());
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if interrupted {
                state.inventory_changed();
                true
            } else {
                false
            }
        };
        if changed {
            crate::daemon::wake();
        }
    }
}

/// One close outlasts a slow commit or shared request, then asks for a retry.
/// The client allows TERMINAL_CLOSE_TIMEOUT, which also covers its teardown.
const CLOSE_FENCE_BUDGET: Duration = Duration::from_secs(10);

fn close_busy() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        "Cagents is busy; retry closing this terminal",
        true,
    )
}

/// Take the writer and read the saved pin under it. A close is routine, so it
/// waits for a free gate without queuing: it holds back no other request, and
/// under steady traffic it refuses at its deadline instead. A held writer must
/// not wait out another thread's durable commit, so it is released while the
/// registry is busy.
fn close_fence<'gate>(
    host: &SharedHost,
    gate: &'gate ControlGate,
    terminal: crate::model::TerminalId,
    deadline: Instant,
) -> Result<(Exclusive<'gate>, Result<Option<String>, String>), ProtocolError> {
    let registry = super::agent_execution::registry(host);
    loop {
        let admission = gate
            .exclusive_when_free_until(deadline)
            .ok_or_else(close_busy)?;
        let registry = match &registry {
            Ok(registry) => registry,
            Err(cause) => return Ok((admission, Err(cause.clone()))),
        };
        let pin = match registry.try_lock() {
            Ok(registry) => Some(registry.retention_pin_generation(terminal)),
            Err(TryLockError::Poisoned(poisoned)) => {
                Some(poisoned.into_inner().retention_pin_generation(terminal))
            }
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(pin) = pin {
            return Ok((admission, pin));
        }
        drop(admission);
        if Instant::now() >= deadline {
            return Err(close_busy());
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// The caller dropped its shared reader. Drain earlier publications and reserve
/// this exact owner under the writer BEFORE any destructive close or cache release.
fn reserve_terminal_close(
    host: &SharedHost,
    terminal: crate::model::TerminalId,
    expected: &crate::terminal::TerminalHandle,
    source: &crate::model::TerminalSession,
    paired: Option<&crate::chat::runtime::Handle>,
    generation: Result<Option<String>, String>,
    capture: Option<&crate::workspace_model::views::CapturedTerminalSource>,
) -> Result<TerminalCloseRetirement, ProtocolError> {
    let gate = control_gate(host);
    let deadline = Instant::now() + CLOSE_FENCE_BUDGET;
    let reserve = |current: Result<Option<String>, String>| -> Result<TerminalCloseRetirement, ProtocolError> {
    ensure_terminal_close_open(host)?;
    let unavailable =
        |message| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true);
    let captured = generation.as_ref().map_err(|cause| {
        unavailable(format!(
            "Saved terminal ownership was unknown before close: {cause}"
        ))
    })?;
    let current = current.map_err(|cause| {
        unavailable(format!(
            "Saved terminal ownership cannot be revalidated before close: {cause}"
        ))
    })?;
    if &current != captured {
        return Err(unavailable(
            "Saved terminal ownership changed before close; no cleanup was started".into(),
        ));
    }
    let (mut reservation, previous) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let pair_matches = match paired {
            Some(actor) => state.chats.get(&terminal).is_some_and(|record| {
                record.handle().same_attachment(actor)
                    && record
                        .paired_terminal
                        .as_ref()
                        .is_some_and(|handle| handle.same_worker(expected))
            }),
            None => true,
        };
        if !pair_matches
            || state.chats.values().any(|record| {
                record
                    .paired_terminal
                    .as_ref()
                    .is_some_and(|handle| handle.same_worker(expected))
                    && paired.is_none_or(|actor| !record.handle().same_attachment(actor))
            })
            || (capture.is_some() && state.removal_in_transition(terminal))
            || super::chat::terminal_claim_pending(&state, terminal)
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "The native conversation changed during close; its terminal pair was retained",
                true,
            ));
        }
        let source = state
            .terminals
            .get(&terminal)
            .filter(|record| {
                record.handle.same_worker(expected)
                    && same_terminal_close_source(&record.session, source)
            })
            .ok_or_else(|| {
                ProtocolError::new(
                    ProtocolErrorCode::TerminalUnavailable,
                    "The terminal changed during close; its current owner and saved pin were retained",
                    true,
                )
            })?
            .session
            .clone();
        if state
            .terminal_retirements
            .get(&terminal)
            .is_some_and(|entry| !entry.handle.same_worker(expected) || entry.failure.is_none())
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                "Terminal cleanup already owns this result; retry after it settles",
                true,
            ));
        }
        let entry = super::state::Retirement::explicit_close(expected.clone());
        let reservation = TerminalCloseRetirement {
            terminal,
            handle: expected.clone(),
            source,
            proof: state.proof_handle(),
            generation,
            ticket: entry.ticket,
            deadline,
            _interrupted: ExplicitCloseGuard {
                host: Arc::downgrade(host),
                terminal,
                ticket: entry.ticket,
            },
            previous: None,
        };
        let previous = state.terminal_retirements.insert(terminal, entry);
        state.inventory_changed();
        (reservation, previous)
    };
    reservation.previous = previous;
    Ok(reservation)
    };
    if let Some(capture) = capture {
        with_source_close_fence(host, &gate, terminal, deadline, capture, reserve)
    } else {
        let (_admission, current) = close_fence(host, &gate, terminal, deadline)?;
        reserve(current)
    }
}

fn source_cleanup_conflict() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::TerminalCloseSourceConflict,
        crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_CONFLICT,
        false,
    )
}

/// Acquire SQL before State, and never wait for the control writer while holding
/// SQL. Readers queued on the registry can therefore finish before the retry.
fn with_source_close_fence<T>(
    host: &SharedHost,
    gate: &ControlGate,
    terminal: crate::model::TerminalId,
    deadline: Instant,
    capture: &crate::workspace_model::views::CapturedTerminalSource,
    reserve: impl FnOnce(Result<Option<String>, String>) -> Result<T, ProtocolError>,
) -> Result<T, ProtocolError> {
    let writer = super::workspace::writer(host)?;
    loop {
        let registry = match writer.try_lock() {
            Ok(registry) => Some(registry),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut registry) = registry {
            let sql = registry
                .source_admission()
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
            let current = sql.retention_pin_generation(terminal);
            if let Some(_admission) = gate.try_exclusive() {
                sql.validate(capture)
                    .map_err(|_| source_cleanup_conflict())?;
                if !matches!(&capture.before.kind, crate::model::CardKind::Terminal(s) if s.id == terminal)
                {
                    return Err(source_cleanup_conflict());
                }
                return reserve(current);
            }
        }
        if Instant::now() >= deadline {
            return Err(close_busy());
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Withdraws a close the terminal answered with work still running: its
/// reservation goes, and any retirement it displaced comes back.
fn withdraw_terminal_close(host: &SharedHost, mut close: TerminalCloseRetirement) {
    let removed = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .terminal_retirements
            .get(&close.terminal)
            .is_some_and(|entry| entry.ticket == close.ticket)
        {
            state.inventory_changed();
            let removed = state.terminal_retirements.remove(&close.terminal);
            if let Some(previous) = close.previous.take() {
                state.terminal_retirements.insert(close.terminal, previous);
            }
            removed
        } else {
            None
        }
    };
    // Dropped once the lock is released, like every retirement entry.
    drop(removed);
}

/// Joining can transfer a still-live original holder to the reaper. Check the
/// held pidfd and exact authenticated receipt outside Host AND control locks.
fn finish_terminal_close(
    host: &SharedHost,
    close: TerminalCloseRetirement,
) -> Result<(), ProtocolError> {
    let retirement =
        close
            .handle
            .completed_retirement_until(&close.source, &close.proof, close.deadline);
    let result = match retirement {
        crate::terminal::TerminalRetirement::Released => Ok(()),
        crate::terminal::TerminalRetirement::Pending => {
            Err("Terminal worker retirement is still pending".into())
        }
        crate::terminal::TerminalRetirement::WaitingForHolder(_) => {
            Err("The original terminal holder has not exited; cleanup is pending".into())
        }
        crate::terminal::TerminalRetirement::Retained(error) => Err(error),
    };
    let error = |message| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true);
    if let Err(message) = result {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        let failed = state
            .terminal_retirements
            .mutate(&close.terminal, |entry| {
                if entry.ticket == close.ticket && entry.handle.same_worker(&close.handle) {
                    entry.failure = Some(message.clone());
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if failed {
            state.inventory_changed();
        }
        return Err(error(message));
    }
    let gate = control_gate(host);
    let (mut admission, current) = close_fence(host, &gate, close.terminal, close.deadline)?;
    ensure_terminal_close_open(host)?;
    // None is a known unpinned local window, not an unavailable Registry.
    // The writer also drains publications that passed their initial check
    // before our reservation. It fences local/shared edits through removal.
    let captured = close.generation.as_ref().map_err(|cause| {
        error(format!(
            "Saved terminal ownership was unknown before close: {cause}"
        ))
    })?;
    let current = current.map_err(|cause| {
        error(format!(
            "Saved terminal ownership cannot be revalidated: {cause}"
        ))
    })?;
    if &current != captured {
        return Err(error(
            "Saved terminal ownership changed during close; retry the retained result".into(),
        ));
    }
    if !close_retirement_is_current(&host.lock().unwrap_or_else(|p| p.into_inner()), &close) {
        return Err(error(
            "Terminal ownership changed while cleanup settled; its cleanup record was retained"
                .into(),
        ));
    }
    if let Ok(Some(generation)) = &close.generation {
        // This commit runs outside the writer. The DELETE fences itself on the
        // generation, and the fresh read below refuses any newer publication.
        drop(admission);
        let result = super::agent_execution::registry(host).and_then(|registry| {
            registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_retention_pin(close.terminal, generation)
        });
        if let Err(cause) = result {
            let message = format!(
                "Saved terminal pin could not be removed; retry the retained cleanup record: {cause}"
            );
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let failed = state
                .terminal_retirements
                .mutate(&close.terminal, |entry| {
                    if entry.ticket == close.ticket && entry.handle.same_worker(&close.handle) {
                        entry.failure = Some(message.clone());
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if failed {
                state.inventory_changed();
            }
            return Err(error(message));
        }
        let (fenced, current) = close_fence(host, &gate, close.terminal, close.deadline)?;
        admission = fenced;
        ensure_terminal_close_open(host)?;
        let current = current.map_err(|cause| {
            error(format!(
                "Saved terminal ownership cannot be revalidated: {cause}"
            ))
        })?;
        if current.is_some() {
            return Err(error(
                "Saved terminal ownership changed during close; retry the retained result".into(),
            ));
        }
    }
    let retired = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if !close_retirement_is_current(&state, &close) {
            return Err(error(
                "The exact terminal changed during pin removal; its cleanup record was retained"
                    .into(),
            ));
        }
        // Released was proved outside both locks. Retiring the exact record
        // settles this original's startup slot, and no other's.
        state.retire_terminal_if_current(close.terminal, &close.handle)
    };
    let retired =
        retired.ok_or_else(|| error("The exact closed terminal is no longer available".into()))?;
    drop(admission);
    drop(retired);
    crate::daemon::wake();
    Ok(())
}

/// Whether a close's `expected` source still names `actual`, as it
/// continues. What the terminal reports about itself, such as the
/// conversation it would resume or its transcript, is not compared: a window
/// can miss those reports, and they never make it another terminal.
fn same_terminal_close_source(
    actual: &crate::model::TerminalSession,
    expected: &crate::model::TerminalSession,
) -> bool {
    actual.same_terminal(expected) && actual.continuity == expected.continuity
}

fn close_retirement_is_current(
    state: &super::state::HostState,
    close: &TerminalCloseRetirement,
) -> bool {
    state
        .terminal_retirements
        .get(&close.terminal)
        .is_some_and(|entry| {
            entry.ticket == close.ticket && entry.handle.same_worker(&close.handle)
        })
        && state.terminals.get(&close.terminal).is_some_and(|record| {
            record.handle.same_worker(&close.handle)
                && same_terminal_close_source(&record.session, &close.source)
        })
        && !state.chats.values().any(|record| {
            record
                .paired_terminal
                .as_ref()
                .is_some_and(|handle| handle.same_worker(&close.handle))
        })
        && !super::chat::terminal_claim_pending(state, close.terminal)
}

#[cfg(test)]
pub(super) fn process_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
) -> Result<RequestOutcome, ProtocolError> {
    let (response, extras, shutdown) =
        process_wire_request(host, client_id, request, None, None).map_err(WireFailure::reply)?;
    Ok((
        response
            .decode()
            .map_err(|message| ProtocolError::new(ProtocolErrorCode::Internal, message, false))?,
        extras,
        shutdown,
    ))
}

/// No client sends this yet; its GitHub read has already spent part of the
/// 120-second device-operation deadline before the writer is wanted. Cleanup is
/// routine, so it waits for a free gate without holding anyone back.
const MERGED_WORKTREE_REMOVAL_PATIENCE: Duration = Duration::from_secs(10);

/// The requests that hold the control gate exclusively, and how long each waits
/// for it: half of what its client allows for the reply, leaving the other
/// half for admitted work.
fn exclusive_patience(request: &ClientRequest) -> Option<Duration> {
    match request {
        // `ControlClient::request_strict` waits five seconds for the reply.
        ClientRequest::PrepareUpgrade { .. }
        | ClientRequest::Shutdown
        | ClientRequest::ShutdownV1 { .. }
        | ClientRequest::ChatRelease { dry_run: false, .. } => Some(Duration::from_millis(2500)),
        // `ControlClient::prepare_confirmed_upgrade` allows sixty seconds.
        ClientRequest::PrepareConfirmedUpgrade { .. } => Some(Duration::from_secs(30)),
        // The chat connection's `return_terminal` waits forty seconds.
        ClientRequest::ChatReturnTerminal { .. } => Some(Duration::from_secs(20)),
        _ => None,
    }
}

/// How long an automatic account switch keeps trying to be admitted, at first
/// and again before it closes the original: half of the seventy seconds its
/// client reads the attach connection for.
const ACCOUNT_SWITCH_PATIENCE: Duration = Duration::from_secs(35);

/// Requests answered from HostState and a send to the terminal worker. They
/// launch nothing and change no ownership, so they are admitted beside a
/// queued exclusive request instead of behind the requests it waits for. They
/// still wait while an exclusive request holds the gate, so no client request
/// reaches a worker during an exclusive section. Most sends never wait; search, copy and
/// clearing scrollback wait up to three seconds, and only while that
/// terminal's worker is preparing its archive.
fn terminal_io_request(request: &ClientRequest) -> bool {
    matches!(
        request,
        ClientRequest::Input { .. }
            | ClientRequest::Key { .. }
            | ClientRequest::Mouse { .. }
            | ClientRequest::Focus { .. }
            | ClientRequest::Scroll { .. }
            | ClientRequest::Resize { .. }
            | ClientRequest::Paste { .. }
            | ClientRequest::SetTheme { .. }
            | ClientRequest::SetVisibility { .. }
            | ClientRequest::Hibernate { .. }
            | ClientRequest::AcknowledgeRedraw { .. }
            | ClientRequest::TerminalAcknowledge { .. }
            | ClientRequest::SearchTerminal { .. }
            | ClientRequest::CopyTerminalSelection { .. }
            | ClientRequest::ClearTerminalScrollback { .. }
    )
}

/// The gate and account locks can refuse a lifecycle operation before it
/// changes anything.
pub(super) fn lifecycle_refusal(error: crate::account::remote::LifecycleError) -> ProtocolError {
    match error {
        crate::account::remote::LifecycleError::Busy => control_gate::busy(),
        crate::account::remote::LifecycleError::ListHeld(held) => {
            ProtocolError::account_list_held(held)
        }
        crate::account::remote::LifecycleError::Failed(message) => {
            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
        }
    }
}

/// Runs checks that admit `request` before it changes anything. An automatic
/// account switch they refuse is marked as refused before any effect, so its
/// client keeps the conversation on its account; the switch's own checks are
/// marked the same way in `chat::recover_account`. Every other request keeps
/// the refusal as it is.
fn admission<T>(
    request: &ClientRequest,
    checks: impl FnOnce() -> Result<T, ProtocolError>,
) -> Result<T, ProtocolError> {
    checks().map_err(|failure| {
        if matches!(
            request,
            ClientRequest::ChatRecoverAccount {
                idle_generation: Some(_),
                ..
            }
        ) {
            failure.not_admitted()
        } else {
            failure
        }
    })
}

fn admit_shared_request(
    host: &SharedHost,
    client: ClientId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    ensure_request_open(host, request)?;
    ensure_startup_recovery_request(host, request)?;
    super::agent_execution::terminals::admit(host, client, request)?;
    super::account_lifecycle::admit(host, request)?;
    super::worktree_removal::admit(host, request)
}

fn admit_shared_request_or_challenge(
    host: &SharedHost,
    client: ClientId,
    request: &ClientRequest,
) -> Result<super::agent_execution::terminals::AdmissionOutcome, ProtocolError> {
    ensure_request_open(host, request)?;
    ensure_startup_recovery_request(host, request)?;
    let outcome = super::agent_execution::terminals::admit_or_challenge(host, client, request)?;
    super::account_lifecycle::admit(host, request)?;
    super::worktree_removal::admit(host, request)?;
    Ok(outcome)
}

fn admit_shared_request_after_sandbox_approval(
    host: &SharedHost,
    client: ClientId,
    request: &ClientRequest,
) -> Result<(), ProtocolError> {
    ensure_request_open(host, request)?;
    ensure_startup_recovery_request(host, request)?;
    super::agent_execution::terminals::admit_after_sandbox_approval(host, client, request)?;
    super::account_lifecycle::admit(host, request)?;
    super::worktree_removal::admit(host, request)
}

const SANDBOX_APPROVAL_POLL: Duration = Duration::from_millis(100);

/// Presents `challenge` on the session's native chat pane and waits without
/// holding [`ControlGate`] until the person allows or denies it, the caller
/// disconnects, the session ends, or the daemon shuts down.
fn await_sandbox_approval(
    host: &SharedHost,
    client: ClientId,
    stream: Option<&UnixStream>,
    challenge: super::agent_execution::terminals::SandboxChallenge,
) -> Result<(), WireFailure> {
    use super::sandbox_approvals::{Decision, notify_chat_changed};

    struct PendingApprovalGuard<'a> {
        host: &'a SharedHost,
        chat_id: crate::model::TerminalId,
        request_id: String,
        finished: bool,
    }

    impl PendingApprovalGuard<'_> {
        fn collect(&mut self) -> Decision {
            self.finished = true;
            let (decision, bumped) = self
                .host
                .services()
                .sandbox_approvals()
                .finish_wait(self.chat_id, &self.request_id);
            if bumped.is_some() {
                notify_chat_changed(self.host, self.chat_id, None);
            }
            decision
        }
    }

    impl Drop for PendingApprovalGuard<'_> {
        fn drop(&mut self) {
            if !self.finished {
                let _ = self.collect();
            }
        }
    }

    let approvals = host.services().sandbox_approvals();
    let (request_id, _, _) =
        approvals.begin(challenge.chat_id, challenge.lineage, challenge.prepared);
    let mut guard = PendingApprovalGuard {
        host,
        chat_id: challenge.chat_id,
        request_id,
        finished: false,
    };
    notify_chat_changed(host, challenge.chat_id, Some(&guard.request_id));

    let refusal = || {
        ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            challenge.refusal.clone(),
            false,
        )
    };

    loop {
        if host.shutting_down() {
            guard.collect();
            return Err(ProtocolError::daemon_shutdown_committed().into());
        }
        if stream.is_some_and(|stream| request_abandoned(stream, false)) {
            guard.collect();
            return Err(WireFailure::Abandoned);
        }
        if !super::agent_execution::terminals::caller_still_live(host, client)
            || !host.chat_presentation().is_live_chat(challenge.chat_id)
        {
            guard.collect();
            return Err(refusal().into());
        }
        if approvals
            .wait_step(&guard.request_id, SANDBOX_APPROVAL_POLL)
            .is_some()
        {
            let final_decision = guard.collect();
            return match final_decision {
                Decision::Allow => Ok(()),
                Decision::Deny | Decision::Withdrawn => Err(refusal().into()),
            };
        }
    }
}

/// Inspect the connection without consuming a pipelined frame. A full
/// hangup can accompany readable input. For an automatic switch only, EOF
/// also withdraws the pending request. Its caller can close the write half
/// and keep reading for the correlated refusal.
fn request_abandoned(stream: &UnixStream, cancel_on_eof: bool) -> bool {
    #[cfg(target_os = "linux")]
    let eof_event = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let eof_event = libc::POLLIN;
    let read_events = if cancel_on_eof { eof_event } else { 0 };
    let mut socket = libc::pollfd {
        fd: stream.as_raw_fd(),
        // Darwin needs a requested event to watch the descriptor for hangup.
        events: libc::POLLOUT | read_events,
        revents: 0,
    };
    loop {
        // SAFETY: socket describes the borrowed stream and poll has no wait.
        let ready = unsafe { libc::poll(&mut socket, 1, 0) };
        if ready >= 0 {
            break;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return true;
        }
    }
    if socket.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return true;
    }
    if socket.revents & read_events == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut byte = 0_u8;
        loop {
            // SAFETY: the descriptor belongs to stream and byte is writable.
            // MSG_PEEK leaves any queued data for the connection reader.
            let read = unsafe {
                libc::recv(
                    socket.fd,
                    (&mut byte as *mut u8).cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if read >= 0 {
                return read == 0;
            }
            match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => continue,
                io::ErrorKind::WouldBlock => return false,
                _ => return true,
            }
        }
    }
}

/// Proves a terminal gone where its recovery lease, process table and
/// authoritative roster of hosted native providers are held.
fn close_terminal_proof(
    host: &SharedHost,
    request: crate::close_proof::CloseProofRequest,
) -> Result<crate::device_service::Reply, ProtocolError> {
    let paths = crate::daemon::RuntimePaths::discover().map_err(|error| {
        ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
    })?;
    let proc_root = std::path::PathBuf::from("/proc");
    #[cfg(debug_assertions)]
    let proc_root = super::fixture_startup_recovery::close_process_table().unwrap_or(proc_root);
    let terminal = request.session.id;
    let hosted_native = |pid, start| hosted_native_provider(host, terminal, pid, start);
    let reply = crate::close_proof::answer(
        request,
        crate::close_proof::Evidence {
            socket: &paths.socket,
            proc_root: &proc_root,
            holder: crate::close_proof::registered_holder,
            lease_wait: crate::close_proof::LEASE_WAIT,
            hosted_native: &hosted_native,
        },
    );
    Ok(crate::device_service::Reply::TerminalCloseProof(reply))
}

fn hosted_native_provider(
    host: &SharedHost,
    terminal: crate::model::TerminalId,
    pid: u32,
    start: u64,
) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    let provider = crate::daemon::holder_registry::Process { pid, start };
    !host.shutting_down()
        && host.startup_state() == crate::terminal_ipc::StartupState::Ready
        && host
            .chat_presentation()
            .hosts_other_live_native_provider(terminal, &provider)
}

/// Runs `request` and waits for all of its answer.
pub(in crate::host) fn process_wire_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
    stream: Option<&UnixStream>,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome<crate::terminal_ipc::PreparedResponse>, WireFailure> {
    let (answer, extras, shutdown) =
        answer_wire_request(host, client_id, request, stream, transcript)?;
    let response = match answer {
        Answer::Now(response) => response,
        Answer::Later(unanswered) => unanswered.settle()?.into(),
    };
    Ok((response, extras, shutdown))
}

/// Runs `request`, holding neither admission nor its connection for a
/// message the provider answers later.
fn answer_wire_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
    stream: Option<&UnixStream>,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome<Answer>, WireFailure> {
    admission(&request, || {
        ensure_request_open(host, &request)?;
        ensure_startup_recovery_request(host, &request)
    })?;
    let gate = control_gate(host);
    // The GitHub read must not monopolize the exclusive admission fence. All
    // authorizing local state is checked again only after that fence is held.
    if let ClientRequest::DeviceOperation {
        operation:
            crate::device_service::Operation::RemoveMergedWorktree {
                request: removal_request,
            },
    } = &request
    {
        let prepared = {
            let _shared = gate.shared();
            ensure_control_open(host)?;
            super::agent_execution::terminals::admit(host, client_id, &request)?;
            crate::worktree_cleanup::PreparedRemoval::prepare(removal_request.clone())
        };
        let removed = match prepared {
            Ok(prepared) => {
                let _exclusive = gate
                    .exclusive_when_free_until(Instant::now() + MERGED_WORKTREE_REMOVAL_PATIENCE)
                    .ok_or_else(control_gate::busy)?;
                ensure_control_open(host)?;
                super::account_lifecycle::ensure_idle(host)?;
                prepared
                    .remove(|windows| {
                        host.lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .allow_automatic_worktree_cleanup(client_id, windows)
                    })
                    .ok()
            }
            Err(_) => None,
        };
        return Ok((
            ServerResponse::DeviceOperation {
                reply: crate::device_service::Reply::MergedWorktreeRemoved(removed),
            }
            .into(),
            Vec::new(),
            false,
        ));
    }
    // The proof reads this daemon through its own socket, as a window on this
    // computer does, so it must not hold admission while it does: an ordinary
    // request taken inside another's admission can deadlock behind a queued
    // exclusive one. It is admitted like any request, then runs on this
    // connection's thread with nothing held, and each read it makes is
    // admitted on its own.
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::CloseTerminalProof(proof),
    } = &request
    {
        {
            let _shared = gate.shared();
            ensure_request_open(host, &request)?;
            ensure_startup_recovery_request(host, &request)?;
            super::agent_execution::terminals::admit(host, client_id, &request)?;
        }
        if stream.is_some_and(|stream| request_abandoned(stream, true)) {
            return Err(WireFailure::Abandoned);
        }
        let reply = close_terminal_proof(host, (**proof).clone())?;
        if stream.is_some_and(|stream| request_abandoned(stream, true)) {
            return Err(WireFailure::Abandoned);
        }
        return Ok((
            ServerResponse::DeviceOperation { reply }.into(),
            Vec::new(),
            false,
        ));
    }
    // Moving an idle conversation to another account copies its history,
    // closes it and waits for the provider to open it there, which takes
    // seconds. The switch fences that conversation and leaves the gate for the
    // slow parts, so nothing else waits for it. Its client can take it back
    // until the original closes.
    if let ClientRequest::ChatRecoverAccount {
        source,
        replacement,
        idle_generation: Some(generation),
        execution_environment,
    } = &request
    {
        // Compiled only into debug builds, and inert outside a native-evidence
        // fixture that asks for it.
        #[cfg(debug_assertions)]
        super::fixture_hold::hold_from_switch(&gate);
        let until = Instant::now() + ACCOUNT_SWITCH_PATIENCE;
        let withdrawn = || stream.is_some_and(|stream| request_abandoned(stream, true));
        let shared = gate.shared_until_while_connected(until, withdrawn)?;
        admission(&request, || admit_shared_request(host, client_id, &request))?;
        let response = super::chat::recover_account(
            host,
            client_id,
            source.clone(),
            replacement.clone(),
            Some(super::chat::AutomaticSwitch {
                generation: *generation,
                shared: Some(shared),
                until,
                withdrawn: &withdrawn,
            }),
            execution_environment.clone(),
        )
        .map_err(|failure| {
            if failure.code == ProtocolErrorCode::NotAdmitted && withdrawn() {
                WireFailure::Abandoned
            } else {
                failure.into()
            }
        })?;
        let extras = dispatch::chat_attachment_extras(host, &response);
        return Ok((response.into(), extras, false));
    }
    // Install only the physical token under a short writer. Provider and
    // registry work runs outside global admission while related starts refuse.
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::AccountLifecycle { operation },
    } = &request
    {
        use crate::account::remote::Operation;
        {
            let _shared = gate.shared();
            ensure_control_open(host)?;
            ensure_startup_recovery_request(host, &request)?;
            super::agent_execution::terminals::admit(host, client_id, &request)?;
        }
        let value = if let Operation::RemovalPlan { id } = operation {
            crate::account::remote::removal_plan(id)
        } else {
            let reservation = match operation {
                Operation::Restore { .. } => {
                    super::account_lifecycle::reserve_restore(host, operation)?
                }
                _ => super::account_lifecycle::Reservation::for_operation(host, operation)?,
            };
            crate::account::remote::execute_reserved(operation.clone(), &reservation)
        }
        .map_err(lifecycle_refusal)?;
        return Ok((
            ServerResponse::DeviceOperation {
                reply: crate::device_service::Reply::AccountLifecycle(value),
            }
            .into(),
            Vec::new(),
            false,
        ));
    }
    use crate::device_service::Operation::{AccountsRead, AccountsRefresh};
    if let ClientRequest::DeviceOperation {
        operation: operation @ (AccountsRead | AccountsRefresh),
    } = &request
    {
        let refresh = matches!(operation, AccountsRefresh);
        if refresh || !crate::account::probe::shell_asked() {
            {
                let _shared = gate.shared();
                ensure_request_open(host, &request)?;
                ensure_startup_recovery_request(host, &request)?;
                super::agent_execution::terminals::admit(host, client_id, &request)?;
            }
            // Shell startup can take seconds. The normal admission below
            // checks again before reading and sweeping the on-disk registry.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| {
                    ProtocolError::new(ProtocolErrorCode::Internal, error.to_string(), false)
                })?;
            runtime.block_on(async {
                if refresh {
                    crate::account::probe::refresh_search_path().await;
                } else {
                    crate::account::probe::search_path().await;
                }
            });
        }
    }
    // Compiled only into debug builds, and inert outside a native-evidence
    // fixture that asks for it.
    #[cfg(debug_assertions)]
    if matches!(
        &request,
        ClientRequest::ShutdownV1 {
            operation: ShutdownOperation::Preflight,
            ..
        }
    ) {
        super::fixture_hold::hold_preflight(&gate);
    }
    // Inventory decisions and commit must wait for all previously admitted
    // effects, including provider closes that finish outside HostState.
    let (_exclusive, mut shared) = match exclusive_patience(&request) {
        Some(patience) => {
            let deadline = Instant::now() + patience;
            let exclusive = if let Some(stream) = stream {
                gate.exclusive_until_while_connected(deadline, || request_abandoned(stream, false))?
            } else {
                gate.exclusive_until(deadline)
                    .ok_or_else(control_gate::busy)?
            };
            (Some(exclusive), None)
        }
        None if exit_inspection_request(&request) => (None, gate.shared_or_exit()),
        // A snapshot waits for the worker's next frame, which can take
        // seconds. It is admitted as terminal I/O only while its read is
        // queued (`state::client_snapshot`), so it neither holds back the
        // input behind it on its connection nor keeps the gate shared.
        None if matches!(request, ClientRequest::Snapshot { .. }) => (None, None),
        None if terminal_io_request(&request) => (None, Some(gate.terminal_io())),
        // A pane close acknowledges quickly or refuses before it is admitted.
        // Its request must never sit behind a writer and gain custody after a
        // restarted window has read the receipt as missing.
        None if matches!(
            request,
            ClientRequest::BeginChatClose { .. }
                | ClientRequest::DeviceOperation {
                    operation: crate::device_service::Operation::CloseTerminalRetained(_),
                }
        ) =>
        {
            (
                None,
                Some(gate.try_shared().ok_or_else(control_gate::busy)?),
            )
        }
        None => (None, Some(gate.shared())),
    };
    let mut sandbox_approval = None;
    match admit_shared_request_or_challenge(host, client_id, &request)? {
        super::agent_execution::terminals::AdmissionOutcome::Admitted => {}
        super::agent_execution::terminals::AdmissionOutcome::AdmittedOutsideSandbox => {
            // The calling process was proved unconfined outside its provider's
            // sandbox (for example, after provider-side escalation). Mint a
            // single-connection approval token so a browser CDP endpoint
            // stays admitted across the 1-second recheck while the session lives.
            sandbox_approval = Some(uuid::Uuid::new_v4());
        }
        super::agent_execution::terminals::AdmissionOutcome::NeedsSandboxApproval(challenge) => {
            // Release control admission while waiting on the person so shutdown,
            // updates, and unrelated requests proceed unimpeded.
            drop(shared.take());
            await_sandbox_approval(host, client_id, stream, challenge)?;
            shared = Some(if terminal_io_request(&request) {
                gate.terminal_io()
            } else {
                gate.shared()
            });
            if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                return Err(WireFailure::Abandoned);
            }
            admit_shared_request_after_sandbox_approval(host, client_id, &request)?;
            sandbox_approval = Some(uuid::Uuid::new_v4());
        }
    }
    if let ClientRequest::Agent {
        authority,
        operation: crate::agent_execution::Operation::Submit(submit),
    } = &request
        && let crate::agent_execution::Destination::New(spec) = &submit.destination
    {
        let accepted = super::agent_execution::spawn(host, authority, submit, spec, |refresh| {
            // Account probes hold their own account-home lock and launch
            // admission. Let shutdown and updates take the control gate while
            // a provider answers, then admit the original request again.
            drop(shared.take());
            refresh.run(host)?;
            shared = Some(gate.shared());
            if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                return Err(WireFailure::Abandoned);
            }
            admit_shared_request(host, client_id, &request)?;
            Ok(())
        })?;
        return Ok((
            ServerResponse::Agent(crate::agent_execution::Reply::Accepted(accepted)).into(),
            Vec::new(),
            false,
        ));
    }
    // A reply to mail a linked device relayed here goes back to that device,
    // which may take a while to reach. Like a slow forge, it must not hold
    // back shutdown, updates or other requests meanwhile.
    if let ClientRequest::Agent {
        authority,
        operation:
            operation @ (crate::agent_execution::Operation::SendMessage(outgoing)
            | crate::agent_execution::Operation::Send(outgoing)
            | crate::agent_execution::Operation::Deliver(outgoing)),
    } = &request
        && let Some(reply) =
            super::agent_execution::mailbox::device_reply(host, authority, outgoing)
                .map_err(agent_acceptance_refusal)?
    {
        use crate::agent_execution::{Operation, Reply, mailbox::Handed};

        drop(shared);
        if stream.is_some_and(|stream| request_abandoned(stream, false)) {
            return Err(WireFailure::Abandoned);
        }
        let sent = reply.send().map_err(agent_acceptance_refusal)?;
        let delivery = if sent.needs_record() {
            let _shared = gate.shared();
            if ensure_control_open(host).is_ok() {
                sent.record().map_err(agent_acceptance_refusal)?
            } else {
                sent.into_delivery()
            }
        } else {
            sent.into_delivery()
        };
        let reply = match operation {
            Operation::SendMessage(_) => Reply::Sent(delivery.sent),
            Operation::Send(_) => Reply::Delivered(delivery),
            _ => Reply::Handed(Handed {
                delivery,
                agent: None,
            }),
        };
        return Ok((ServerResponse::Agent(reply).into(), Vec::new(), false));
    }
    if let ClientRequest::Command {
        authority,
        operation: crate::commands::Request::Run(run),
    } = &request
    {
        use super::commands::Preparation;
        use crate::commands::Response;

        // A run may read Git remotes and ask GitHub. Keep those reads outside
        // control admission so a slow forge cannot hold back other surfaces.
        drop(shared);
        let response = match super::commands::prepare(host, authority, run) {
            Ok(Preparation::Done(response)) => response,
            Err(error) => Response::Refused(error),
            Ok(Preparation::Start(prepared)) => {
                if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                    return Err(WireFailure::Abandoned);
                }
                let _shared = gate.shared();
                ensure_request_open(host, &request)?;
                ensure_startup_recovery_request(host, &request)?;
                super::agent_execution::terminals::admit(host, client_id, &request)?;
                super::commands::accept(host, authority, run, *prepared)
                    .unwrap_or_else(Response::Refused)
            }
        };
        return Ok((ServerResponse::Command(response).into(), Vec::new(), false));
    }
    // Retained originals are outside the session inventory. Refuse before
    // publishing a preflight capability or requesting termination. This only
    // observes custody already published now; quarantine can publish later.
    // A malformed wire revision keeps its existing UnsupportedVersion result.
    let shutdown_request = matches!(&request, ClientRequest::Shutdown)
        || matches!(&request, ClientRequest::ShutdownV1 { version, .. }
            if *version == SHUTDOWN_VERSION);
    // Retrying an already committed stop only schedules another custody check.
    let shutdown_admission = shutdown_request
        && !(exit_retry_request(&request)
            && host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .ordinary_exit_cleanup_failed());
    let inspect_upgrade = matches!(&request, ClientRequest::UpgradeImpact { .. });
    if (shutdown_admission
        || inspect_upgrade
        || matches!(
            &request,
            ClientRequest::PrepareUpgrade { .. } | ClientRequest::PrepareConfirmedUpgrade { .. }
        ))
        && ensure_upgrade_cleanup_reconciled(
            host,
            &gate,
            &mut shared,
            _exclusive.is_some(),
            shutdown_admission || inspect_upgrade,
        )?
    {
        admit_shared_request(host, client_id, &request)?;
    }
    if matches!(request, ClientRequest::ChatCloseRetained { .. })
        && stream.is_some_and(|stream| request_abandoned(stream, true))
    {
        return Err(WireFailure::Abandoned);
    }
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::CloseTerminalRetained(close),
    } = &request
    {
        let abandoned = || stream.is_some_and(|stream| request_abandoned(stream, true));
        if abandoned() {
            return Err(WireFailure::Abandoned);
        }
        terminal_retained_close::close(host, close, abandoned)?;
        return Ok((
            ServerResponse::DeviceOperation {
                reply: crate::device_service::Reply::TerminalRetainedClosed,
            }
            .into(),
            Vec::new(),
            false,
        ));
    }
    if let ClientRequest::ChatRead {
        chat_id,
        after_generation,
    } = request
    {
        return super::chat::read_presentation(host, client_id, chat_id, after_generation, shared)
            .map(|response| (response.into(), Vec::new(), false))
            .map_err(WireFailure::from);
    }
    if matches!(request, ClientRequest::ChatDeliver { .. }) {
        let begun = super::chat::begin_admitted(host, client_id, request, &mut shared)?;
        return Ok((begun.into(), Vec::new(), false));
    }
    if let Some(approval) = sandbox_approval
        && let ClientRequest::Browser(browser_req) = request
    {
        let reply =
            super::workspace::browser_with_approval(host, client_id, browser_req, Some(approval))?;
        crate::daemon::wake();
        return Ok((ServerResponse::Browser(reply).into(), Vec::new(), false));
    }
    let (response, extras, shutdown) =
        process_admitted_request(host, client_id, request, shared, false, stream, transcript)?;
    Ok((response.into(), extras, shutdown))
}

/// Reconciles stale/unreferenced terminal retirements before checking upgrade
/// custody. Returns `true` when shared control admission was temporarily
/// released and re-acquired.
fn ensure_upgrade_cleanup_reconciled<'gate>(
    host: &SharedHost,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    holds_exclusive: bool,
    check_retained: bool,
) -> Result<bool, ProtocolError> {
    if check_retained && crate::daemon::child_reaper::has_retained_ownership() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            super::state::RETAINED_CHILD_CLEANUP_MESSAGE,
            true,
        ));
    }
    let has_reconcilable = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        if state.has_local_startup_cleanup() {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                super::state::LOCAL_STARTUP_CLEANUP_MESSAGE,
                true,
            ));
        }
        if state.terminal_retirements.is_empty() {
            return Ok(false);
        }
        state.terminal_retirements.iter().any(|(id, entry)| {
            entry.failure.is_some()
                || (!entry.explicit_close
                    && !state
                        .terminals
                        .get(id)
                        .is_some_and(|record| record.handle.same_worker(&entry.handle)))
        })
    };
    let mut reacquired_shared = false;
    if has_reconcilable {
        if holds_exclusive {
            super::lifecycle::reconcile_terminal_retirements_exclusive(host);
        } else {
            drop(shared.take());
            if let Some(_admission) =
                gate.exclusive_until(Instant::now() + Duration::from_millis(250))
            {
                super::lifecycle::reconcile_terminal_retirements_exclusive(host);
            }
            *shared = Some(gate.shared());
            reacquired_shared = true;
        }
    }
    ensure_upgrade_cleanup(host, check_retained)?;
    Ok(reacquired_shared)
}

/// The same outstanding custody refuses a review before it can interrupt work.
fn ensure_upgrade_cleanup(host: &SharedHost, check_retained: bool) -> Result<(), ProtocolError> {
    if check_retained && crate::daemon::child_reaper::has_retained_ownership() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            super::state::RETAINED_CHILD_CLEANUP_MESSAGE,
            true,
        ));
    }
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.has_local_startup_cleanup() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            super::state::LOCAL_STARTUP_CLEANUP_MESSAGE,
            true,
        ));
    }
    if !state.terminal_retirements.is_empty() {
        let mut failed_items = Vec::new();
        let mut pending_items = Vec::new();
        for (&id, entry) in &state.terminal_retirements {
            let label = state.terminal_retirement_label(id);
            if let Some(failure) = &entry.failure {
                failed_items.push(format!("{label}: {failure}"));
            } else {
                pending_items.push(label);
            }
        }
        let message = if !failed_items.is_empty() {
            format!(
                "Terminal retirement is unconfirmed for {}; explicitly close the retained result before shutdown or upgrade",
                failed_items.join("; ")
            )
        } else {
            format!(
                "Terminal retirement is pending for {}; retry shutdown or upgrade after cleanup settles",
                pending_items.join(", ")
            )
        };
        return Err(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            message,
            true,
        ));
    }
    Ok(())
}

fn validate_cleanup_source(
    state: &super::state::HostState,
    expected: Option<&(
        crate::model::TerminalSession,
        crate::workspace_model::views::TerminalRemovalBasis,
    )>,
) -> Result<(), ProtocolError> {
    if let Some((source, basis)) = expected {
        if !state.terminals.contains_key(&source.id) {
            return Err(ProtocolError::new(
                ProtocolErrorCode::TerminalCloseSourceAbsent,
                crate::terminal_ipc::TERMINAL_CLOSE_SOURCE_ABSENT,
                false,
            ));
        }
        let valid = match basis {
            crate::workspace_model::views::TerminalRemovalBasis::Worker { owner, instance } => {
                owner == state.proof()
                    && owner.is_complete()
                    && !instance.is_nil()
                    && state.terminals.get(&source.id).is_some_and(|record| {
                        if record.handle.execution_instance() != *instance {
                            return false;
                        }
                        state
                            .descriptor(0, source.id)
                            .is_ok_and(|descriptor| descriptor.session.same_terminal(source))
                    })
            }
            _ => false,
        };
        if !valid {
            return Err(source_cleanup_conflict());
        }
    }
    Ok(())
}

/// The socket a window's browser relay sends after its request, in a
/// descriptor frame of its own.
fn take_relay_socket(stream: Option<&UnixStream>) -> Result<UnixStream, ProtocolError> {
    let refused =
        |message: String| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false);
    let stream = stream
        .ok_or_else(|| refused("A browser relay is handed over on a local connection".into()))?;
    let ((), descriptors) = crate::descriptor_frame::receive_json_with_fds_until::<()>(
        stream,
        std::time::Instant::now() + std::time::Duration::from_secs(5),
        crate::browser_agent::RELAY_FRAME,
        1,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .map_err(|error| {
        refused(format!(
            "The browser relay's socket did not arrive: {error}"
        ))
    })?;
    let socket = descriptors
        .into_iter()
        .next()
        .ok_or_else(|| refused("The browser relay sent no socket".into()))?;
    Ok(UnixStream::from(socket))
}

fn oversized_resume() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        "The terminal resume reply exceeds a frame; reconnect and attach terminals separately",
        false,
    )
}

/// Start the hold at the attachment's replay cut, after admission and while
/// publishers still cannot observe the new subscription.
fn attach_for_replay(
    state: &mut HostState,
    client_id: ClientId,
    terminal_id: TerminalId,
) -> Result<TerminalDescriptor, ProtocolError> {
    let terminal = state.attach(client_id, terminal_id)?;
    if let Some(delivery) = state.clients.get(&client_id) {
        delivery.hold_terminal(terminal_id);
    }
    Ok(terminal)
}

pub(super) fn prepare_resume(
    host: &SharedHost,
    client_id: ClientId,
    cursors: Vec<ResumeCursor>,
    proof: &HostSessionProof,
    request_id: u64,
    version: u16,
    hello: Option<(Capabilities, Option<crate::device::DeviceId>)>,
) -> Result<
    (
        Vec<crate::terminal_ipc::TerminalDescriptor>,
        Vec<ServerMessage>,
    ),
    ProtocolError,
> {
    let gate = control_gate(host);
    // A plain handshake publishes only the already authenticated host proof.
    // Resume still waits for admitted mutations so it can attach safely.
    let _control = if cursors.is_empty() {
        gate.shared_or_exit()
    } else {
        Some(gate.shared())
    };
    {
        let lifecycle = host.lifecycle().snapshot();
        let allowed_during_exit = lifecycle.ordinary_exit_cleanup_pending()
            || (cursors.is_empty() && lifecycle.ordinary_exit_admitted());
        if lifecycle.shutting_down() && !allowed_during_exit {
            // A refused Connect has admitted no mutations or uncertain writes.
            // The exact proof validation retains its permanent identity refusal.
            let mut failure = ProtocolError::daemon_shutdown_committed();
            failure.retryable = true;
            return Err(failure);
        }
    }
    #[cfg(target_os = "macos")]
    if !cursors.is_empty() && host.lifecycle().has_parked_update() {
        // An empty handshake can inspect StartupState. A resume attaches to
        // the terminal and can change presentation, so it waits for promotion.
        return Err(super::recovery_admission::restoring_terminals());
    }
    let mut resumed = Vec::new();
    let mut replay = Vec::new();
    // Measure both copies of the proof and the actual request ID. A large
    // single descriptor must still be resumable whenever its frame fits.
    let envelope = ServerEnvelopeRef {
        version,
        request_id: Some(request_id),
        proof,
        message: &ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
    };
    let size = match hello {
        Some((capabilities, id)) => {
            postcard::experimental::serialized_size(&capabilities.with_device_id(envelope, id))
        }
        None => postcard::experimental::serialized_size(&envelope),
    };
    let mut remaining = size
        .ok()
        .and_then(|size| MAX_FRAME_BYTES.checked_sub(size))
        .ok_or_else(oversized_resume)?;
    for cursor in cursors {
        if super::account_lifecycle::ensure_terminal(host, cursor.terminal_id).is_err() {
            continue;
        }
        let (terminal, events, worker) = {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            if state
                .ensure_retention_available(&[cursor.terminal_id])
                .is_err()
            {
                continue;
            }
            let Some((mut state, transcript)) =
                resolve_current_transcript(host, state, cursor.terminal_id)
            else {
                continue;
            };
            let Ok(mut terminal) = attach_for_replay(&mut state, client_id, cursor.terminal_id)
            else {
                continue;
            };
            terminal.transcript = transcript;
            let size = crate::terminal_ipc::encoding_for(version, || {
                postcard::experimental::serialized_size(&terminal)
            })
            .map_err(|_| oversized_resume())?;
            // The empty encoding already paid one byte for the vector length.
            let count_extra = postcard::experimental::serialized_size(&(resumed.len() + 1))
                .map_err(|_| oversized_resume())?
                - 1;
            remaining = remaining
                .checked_sub(size)
                .filter(|remaining| *remaining >= count_extra)
                .ok_or_else(oversized_resume)?;
            state.resume_presentation(client_id, cursor.terminal_id, cursor.generation);
            let events = state
                .replay_events(cursor.terminal_id, cursor.event_sequence)
                .unwrap_or_default();
            let worker = state.worker_marker(cursor.terminal_id)?;
            (terminal, events, worker)
        };
        let snapshot =
            super::state::client_snapshot(host, client_id, cursor.terminal_id, cursor.generation)?;
        let mut messages = replay_messages(
            cursor.terminal_id,
            events,
            snapshot,
            terminal.generation,
            terminal.event_sequence,
        );
        messages.insert(0, worker);
        let prepared = (terminal, messages);
        resumed.push(prepared.0);
        replay.extend(prepared.1);
    }
    Ok((resumed, replay))
}

fn replay_messages(
    terminal_id: crate::model::TerminalId,
    events: Vec<(u64, WireTerminalEvent)>,
    snapshot: Option<TerminalSnapshot>,
    generation: u64,
    event_sequence: u64,
) -> Vec<ServerMessage> {
    let mut messages = events
        .into_iter()
        .map(|(sequence, event)| ServerMessage::Event {
            terminal_id,
            sequence,
            event,
        })
        .collect::<Vec<_>>();
    if let Some(snapshot) = snapshot {
        messages.push(ServerMessage::Snapshot {
            terminal_id,
            snapshot,
        });
    }
    messages.push(ServerMessage::Synchronized {
        terminal_id,
        generation,
        event_sequence,
    });
    messages
}

fn attach_terminal_for_replay(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: crate::model::TerminalId,
    after_generation: u64,
    after_event_sequence: u64,
    expected_worker: Option<uuid::Uuid>,
) -> Result<RequestOutcome, ProtocolError> {
    let (terminal, events, worker) = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(instance) = expected_worker
            && !state.current_metadata_worker(
                terminal_id,
                &crate::workspace_model::views::TerminalRemovalBasis::Worker {
                    owner: state.proof().clone(),
                    instance,
                },
            )
        {
            return Err(ProtocolError::new(
                ProtocolErrorCode::ProofMismatch,
                "The device no longer hosts the recovered terminal worker",
                false,
            ));
        }
        let terminal = attach_for_replay(&mut state, client_id, terminal_id)?;
        let terminal = DescriptorProjection::new(terminal, &state.terminals[&terminal_id].handle);
        state.resume_presentation(client_id, terminal_id, after_generation);
        let events = state.replay_events(terminal_id, after_event_sequence)?;
        let worker = state.worker_marker(terminal_id)?;
        (terminal, events, worker)
    };
    let snapshot = super::state::client_snapshot(host, client_id, terminal_id, after_generation)?;
    let terminal = terminal.resolve_transcript();
    let mut extras = replay_messages(
        terminal_id,
        events,
        snapshot,
        terminal.generation,
        terminal.event_sequence,
    );
    extras.insert(0, worker);
    Ok((ServerResponse::Attached { terminal }, extras, false))
}

fn current_proof(host: &SharedHost) -> HostSessionProof {
    host.proof().clone()
}

fn push_response(
    delivery: &Arc<DeliveryQueue>,
    proof: &HostSessionProof,
    request_id: u64,
    response: impl Into<crate::terminal_ipc::PreparedResponse>,
) -> Result<(), ()> {
    delivery
        .push(super::delivery::Outbound::response(
            proof,
            request_id,
            response.into(),
        ))
        .map_err(|_| ())
}

fn push_error(
    delivery: &Arc<DeliveryQueue>,
    host: &SharedHost,
    request_id: u64,
    error: ProtocolError,
) -> Result<(), ()> {
    delivery
        .push(ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: current_proof(host),
            message: ServerMessage::Error(error),
        })
        .map_err(|_| ())
}

/// Answers a message once its provider has, on a thread of its own. Stop, an
/// approval and the transcript share this connection, and a provider that is
/// slow to answer must not hold them. Each such message keeps its place in
/// the delivery ledger until then, which bounds how many a conversation has.
fn answer_later(
    host: &SharedHost,
    client_id: ClientId,
    delivery: &Arc<DeliveryQueue>,
    request_id: u64,
    unanswered: super::chat::Unanswered,
) {
    let answering = {
        let (host, delivery) = (Arc::clone(host), Arc::clone(delivery));
        // A connection that closed meanwhile hears nothing. The outcome is
        // saved all the same, for whoever asks for the message next.
        move || {
            let _ = match unanswered.settle() {
                Ok(response) => {
                    push_response(&delivery, &current_proof(&host), request_id, response)
                }
                Err(error) => push_error(&delivery, &host, request_id, error),
            };
        }
    };
    if let Err(error) = thread::Builder::new()
        .name(format!("cagentsd-answer-{client_id}"))
        .spawn(answering)
    {
        tracing::warn!(client_id, %error, "cannot wait for a message's answer");
        let _ = push_error(
            delivery,
            host,
            request_id,
            super::chat::Unanswered::unknown(),
        );
    }
}

fn writer_loop(mut stream: UnixStream, delivery: Arc<DeliveryQueue>) {
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    while let Some(message) = delivery.pop() {
        if let Err(error) = message.write(&mut codec, &mut stream) {
            // Queued frames cannot be delivered, so there is nothing to drain
            // and the peer only sees the EOF below; `abort` records why.
            delivery.abort(error);
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
pub(in crate::host) mod tests;
