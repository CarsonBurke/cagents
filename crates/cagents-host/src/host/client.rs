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

mod named;
mod project_sessions;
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

enum WireFailure {
    Refused(ProtocolError),
    Abandoned,
}

impl From<ProtocolError> for WireFailure {
    fn from(error: ProtocolError) -> Self {
        Self::Refused(error)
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
            Self::Abandoned => ProtocolError::new(
                ProtocolErrorCode::NotAdmitted,
                "The client withdrew the request while it was waiting for the daemon",
                false,
            ),
        }
    }
}

pub(crate) fn serve(stream: UnixStream, client_id: ClientId, host: SharedHost) {
    serve_connection(
        stream,
        client_id,
        host,
        |host, client, request, stream, transcript| {
            process_wire_request(host, client, request, Some(stream), transcript)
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
fn serve_with<R: Into<crate::terminal_ipc::PreparedResponse>>(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    handle: fn(&SharedHost, ClientId, ClientRequest) -> Result<RequestOutcome<R>, ProtocolError>,
) {
    serve_connection(stream, client_id, host, |host, client, request, _, _| {
        handle(host, client, request).map_err(WireFailure::from)
    });
}

fn serve_connection<R: Into<crate::terminal_ipc::PreparedResponse>>(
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
            process_wire_request(host, client, request, Some(reader), transcript)
        },
        fixture_user,
    );
}

fn serve_connection_inner<R: Into<crate::terminal_ipc::PreparedResponse>>(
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
            if presenter.as_ref().is_some_and(|presenter| presenter.person) {
                requires_session_authority = false;
            }
            let pid = peer.map(|peer| peer.pid);
            #[cfg(feature = "development")]
            {
                fixture_peer = pid;
            }
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_client_peer(client_id, pid, requires_session_authority, presenter);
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
                .and_then(|_| host.lock().unwrap_or_else(|p| p.into_inner()).device_id);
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
            && let Some(presenter) = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .client_presenter(client_id)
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
                let proof = current_proof(&host);
                let response = match response.into() {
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
    Arc::clone(&host.lock().unwrap_or_else(|p| p.into_inner()).control_gate)
}

pub(super) fn ensure_control_open(host: &SharedHost) -> Result<(), ProtocolError> {
    if host.lock().unwrap_or_else(|p| p.into_inner()).shutting_down {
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
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if !state.shutting_down
        || (state.ordinary_exit_admitted() && request.is_some_and(exit_inspection_request))
    {
        return Ok(());
    }
    if !state.ordinary_exit_cleanup_pending() {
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
        )
    ) || (state.ordinary_exit_cleanup_failed() && request.is_some_and(exit_retry_request))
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
            if control.is_none() || (state.shutting_down && !state.ordinary_exit_cleanup_pending())
            {
                // Shutdown owns the remaining session state. Removing delivery is
                // safe, but unregistering would enqueue visibility/redraw effects
                // after the upgrade's terminal snapshots have been committed.
                state.forget_client_delivery(client_id);
                (Vec::new(), false)
            } else {
                let held_followups = state
                    .held_followups
                    .values()
                    .any(|holders| holders.contains(&client_id));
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
    let (work, device_stats) = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        (state.work.clone(), state.device_stats.clone())
    };
    device_stats.unwatch(client_id);
    crate::device_service::image_upload::forget_connection(client_id);
    crate::device_service::file_upload::forget_connection(client_id);
    crate::device_service::file_download::forget_connection(client_id);
    crate::device_service::editor_save::forget_connection(client_id);
    if let Some(work) = work {
        work.unwatch(client_id);
        work.unwatch_conversation(client_id);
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
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    if state.terminal_close_admission_open() {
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
            (record.session.launch.provider == crate::agent::Provider::Codex
                || record.owns_execution_console())
                && record
                    .session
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
            Ok(record.handle.clone())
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
            if let Some(entry) = state.terminal_retirements.get_mut(&self.terminal)
                && entry.ticket == self.ticket
                && entry.explicit_close
                && entry.failure.is_none()
            {
                entry.failure = Some("Explicit close was interrupted before cleanup could be confirmed; retry the retained result".into());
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
                record.handle.same_attachment(actor)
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
                    && paired.is_none_or(|actor| !record.handle.same_attachment(actor))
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
        let source = state.terminals.get(&terminal)
            .filter(|record| record.handle.same_worker(expected) && record.session == *source)
            .ok_or_else(|| ProtocolError::new(ProtocolErrorCode::TerminalUnavailable,
                "The terminal changed during close; its current owner and saved pin were retained", true))?
            .session.clone();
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
        if let Some(entry) = state.terminal_retirements.get_mut(&close.terminal)
            && entry.ticket == close.ticket
            && entry.handle.same_worker(&close.handle)
        {
            entry.failure = Some(message.clone());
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
            if let Some(entry) = state.terminal_retirements.get_mut(&close.terminal)
                && entry.ticket == close.ticket
                && entry.handle.same_worker(&close.handle)
            {
                entry.failure = Some(message.clone());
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
        // Released was proved outside both locks. Clear only this original's
        // startup slot while its exact record still exists, then compact it.
        state.startup_closed(close.terminal, &close.handle);
        state.retire_terminal_if_current(close.terminal, &close.handle)
    };
    let retired =
        retired.ok_or_else(|| error("The exact closed terminal is no longer available".into()))?;
    drop(admission);
    drop(retired);
    crate::daemon::wake();
    Ok(())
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
            record.handle.same_worker(&close.handle) && record.session == close.source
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
        // An account switch reads its attach connection for seventy seconds.
        ClientRequest::ChatRecoverAccount {
            idle_generation: Some(_),
            ..
        } => Some(Duration::from_secs(35)),
        _ => None,
    }
}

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
fn admission(
    request: &ClientRequest,
    checks: impl FnOnce() -> Result<(), ProtocolError>,
) -> Result<(), ProtocolError> {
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
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    !state.shutting_down
        && state.startup_state() == crate::terminal_ipc::StartupState::Ready
        && state.chats.values().any(|record| {
            record.session.id != terminal
                && record.session.terminal.is_none()
                && record.session.proof.as_ref() == Some(state.proof())
                && record.handle.hosts_live_native_provider(&provider)
        })
}

fn process_wire_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
    stream: Option<&UnixStream>,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome<crate::terminal_ipc::PreparedResponse>, WireFailure> {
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
                let automatic_switch = matches!(
                    request,
                    ClientRequest::ChatRecoverAccount {
                        idle_generation: Some(_),
                        ..
                    }
                );
                gate.exclusive_until_while_connected(deadline, || {
                    request_abandoned(stream, automatic_switch)
                })
                .map_err(|failure| match failure {
                    WaitFailure::Busy => control_gate::busy().into(),
                    WaitFailure::Abandoned => WireFailure::Abandoned,
                })?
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
    admission(&request, || admit_shared_request(host, client_id, &request))?;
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
        let delivery = reply.send().map_err(agent_acceptance_refusal)?;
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
            .map(|response| (response, Vec::new(), false))
            .map_err(WireFailure::from);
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
                        state.descriptor(0, source.id).is_ok_and(|descriptor| {
                            let mut current = descriptor.session;
                            current.continuity = source.continuity.clone();
                            current == *source
                        })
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

fn process_admitted_request(
    host: &SharedHost,
    client_id: ClientId,
    request: ClientRequest,
    mut shared: Option<Shared<'_>>,
    inventory_close: bool,
    stream: Option<&UnixStream>,
    transcript: Option<&std::path::Path>,
) -> Result<RequestOutcome, ProtocolError> {
    // Adapt the additive request to the established close paths. Its original
    // source is checked under the same lock that selects the resident handle;
    // the existing close reservation then retains that exact handle.
    let mut cleanup_capture = None;
    let (request, cleanup_source) = match request {
        ClientRequest::CloseTerminalSource {
            session,
            basis,
            completed_only,
            allow_active,
            capture,
        } => {
            cleanup_capture = capture;
            let request = if completed_only {
                ClientRequest::ReleaseCompletedTerminal {
                    session: session.clone(),
                    allow_active,
                }
            } else {
                ClientRequest::CloseTerminalChecked {
                    terminal_id: session.id,
                    allow_active,
                }
            };
            (request, Some((session, basis)))
        }
        request => (request, None),
    };
    let notification_watch = matches!(&request, ClientRequest::WatchNotifications { .. });
    match request {
        ClientRequest::DeviceOperation {
            operation:
                crate::device_service::Operation::Git {
                    root,
                    operation:
                        operation @ (crate::device_service::GitOperation::RemoveWorktree { .. }
                        | crate::device_service::GitOperation::CloseAndRemoveWorktree {
                            ..
                        }),
                },
        } => {
            use crate::device_service::GitOperation;
            drop(shared);
            let (name, close_sessions) = match operation {
                GitOperation::RemoveWorktree { name } => (name, false),
                GitOperation::CloseAndRemoveWorktree { name } => (name, true),
                _ => unreachable!("only device worktree removal was matched"),
            };
            let reply =
                project_sessions::remove_worktree(host, client_id, root, &name, close_sessions)?;
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::CloseSessions(scope),
        } => {
            drop(shared);
            let reply = project_sessions::close(
                host,
                client_id,
                scope,
                crate::instance::local_window_database_paths,
            )?;
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::DeviceOperation {
            operation: crate::device_service::Operation::Write { .. },
        } => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "Update the window's cagents installation before saving files on this device.",
            false,
        )),
        ClientRequest::DeviceOperation { operation } => {
            if let crate::device_service::Operation::AccountReset { request } = operation {
                let actor = super::agent_execution::terminals::reset_actor(host, client_id)?;
                let outcome = super::agent_execution::account_info::consume(host, request, actor)
                    .map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                })?;
                let value = serde_json::to_value(outcome).map_err(|_| {
                    ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        "The reset result could not be encoded; refresh usage before retrying",
                        false,
                    )
                })?;
                return Ok((
                    ServerResponse::DeviceOperation {
                        reply: crate::device_service::Reply::AccountReset(value),
                    },
                    Vec::new(),
                    false,
                ));
            }
            match &operation {
                crate::device_service::Operation::AccountLifecycle { .. } => {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "Account operations require daemon admission",
                        false,
                    ));
                }
                crate::device_service::Operation::Skills { launch } => {
                    super::account_lifecycle::ensure_launch(
                        host,
                        &launch.recipe.working_directory,
                        &launch.recipe.environment,
                        &Default::default(),
                        true,
                    )?;
                    super::account_lifecycle::ensure_launch(
                        host,
                        &launch.recipe.working_directory,
                        &launch.recipe.environment,
                        &crate::account::launch_credential_overrides(&launch.recipe),
                        true,
                    )?;
                }
                crate::device_service::Operation::AccountsUpdate { registry, .. } => {
                    let proposed = serde_json::from_value(registry.clone()).map_err(|error| {
                        ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            format!("Invalid account preferences: {error}"),
                            false,
                        )
                    })?;
                    super::account_lifecycle::ensure_update(host, &proposed)?;
                }
                crate::device_service::Operation::AccountLogin { account }
                | crate::device_service::Operation::AccountProbe { account, .. }
                | crate::device_service::Operation::AccountProbeAfterLogin { account } => {
                    super::account_lifecycle::ensure_paths(host, account.resolved_home())?;
                }
                _ => {}
            }
            let reply = match operation {
                crate::device_service::Operation::AccountDefault {
                    expected_revision,
                    provider,
                    selection,
                } => {
                    crate::device_service::account_default(expected_revision, provider, &selection)
                        .map_err(lifecycle_refusal)?
                }
                crate::device_service::Operation::AccountsUpdate {
                    expected_revision,
                    registry,
                } => crate::device_service::update_accounts(expected_revision, registry)
                    .map_err(lifecycle_refusal)?,
                crate::device_service::Operation::StageImagePart(part) => {
                    crate::device_service::image_upload::receive(client_id, part).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                crate::device_service::Operation::StageFilePart(part) => {
                    crate::device_service::file_upload::receive(client_id, part).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                // The first part copies and hashes up to 256 MiB, touching
                // nothing of the host's, so it doesn't hold back shutdown or
                // an upgrade.
                crate::device_service::Operation::ReadFilePart(request) => {
                    drop(shared);
                    crate::device_service::file_download::serve(client_id, request).map_err(
                        |message| {
                            ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                        },
                    )?
                }
                operation => {
                    use crate::device_service::{self, Operation};
                    let reply = match operation {
                        Operation::AccountsRead | Operation::AccountsRefresh => {
                            device_service::accounts(|| drop(shared))
                        }
                        Operation::Repository(request) => {
                            cagents_source_control::device::execute_for_peer(
                                request,
                                stream.map(AsFd::as_fd),
                            )
                        }
                        Operation::RepositorySave(part) => {
                            device_service::editor_save::receive(client_id, part, |write| {
                                cagents_source_control::device::execute_request_for_peer(
                                    crate::repository::RepositoryRequest::WriteFile(write),
                                    stream.map(AsFd::as_fd),
                                )
                            })
                            .map(|reply| {
                                reply.unwrap_or(device_service::Reply::RepositorySavePending)
                            })
                        }
                        // A page reads up to hundreds of transcripts, which
                        // must not hold back shutdown or an upgrade, so
                        // reading lets the gate go. Asking an agent starts
                        // it in its account home, so that keeps the gate an
                        // account operation waits for, as a probe does.
                        Operation::ConversationHistory(request) => {
                            // A test keeps nothing beside the instance's caches.
                            let store = (!cfg!(test))
                                .then(cagents_conversation_history::device::store_path)
                                .flatten();
                            cagents_conversation_history::device::execute(
                                &request,
                                store,
                                |account| {
                                    let Some(account) = account else {
                                        return Ok(None);
                                    };
                                    super::account_lifecycle::ensure_paths(
                                        host,
                                        account.resolved_home(),
                                    )
                                    .map_err(|error| error.message)?;
                                    Ok(Some(shared))
                                },
                            )
                            .map(device_service::Reply::ConversationHistory)
                        }
                        operation => device_service::execute(operation),
                    };
                    reply.map_err(|message| {
                        ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                    })?
                }
            };
            Ok((ServerResponse::DeviceOperation { reply }, Vec::new(), false))
        }
        ClientRequest::Authenticate { authority } => {
            super::agent_execution::terminals::authenticate(host, client_id, &authority)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::DeviceTrust { request } => {
            drop(shared);
            let reply = super::device_trust::process(host, request)?;
            Ok((ServerResponse::DeviceTrust(reply), Vec::new(), false))
        }
        ClientRequest::PeerChallenge => {
            let nonce = super::device_trust::challenge(host, client_id)?;
            Ok((ServerResponse::PeerChallenge { nonce }, Vec::new(), false))
        }
        ClientRequest::PeerAuthenticate { peer, claim, proof } => {
            drop(shared);
            let authority =
                super::device_trust::authenticate(host, client_id, peer, &claim, &proof)?;
            Ok((
                ServerResponse::PeerAuthenticated { authority },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::SignDeviceChallenge {
            authority,
            device,
            nonce,
        } => {
            drop(shared);
            let (peer, claim, proof) =
                super::device_trust::sign(host, &authority, &device, &nonce)?;
            Ok((
                ServerResponse::DeviceProof { peer, claim, proof },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::RetiredChannelWork => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_CHANNEL_WORK,
            false,
        )),
        ClientRequest::ProviderStatus => {
            drop(shared);
            let providers = super::provider_status::snapshot()?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::ProviderUpdate { provider } => {
            drop(shared);
            let providers = super::provider_update::request(
                host,
                provider,
                super::provider_update::Operation::Update,
            )?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::ProviderManage { provider } => {
            drop(shared);
            let providers = super::provider_update::request(
                host,
                provider,
                super::provider_update::Operation::Manage,
            )?;
            Ok((ServerResponse::ProviderStatus(providers), Vec::new(), false))
        }
        ClientRequest::Candidates { authority, request } => {
            let candidates = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .candidates
                .clone()
                .ok_or_else(|| super::candidates::invalid("Candidates are unavailable"))?;
            // Git discovery runs outside shared control admission. The service
            // reacquires admission before any durable candidate or agent write.
            drop(shared);
            let response = candidates.process(host, authority, request)?;
            Ok((
                ServerResponse::Candidates(Box::new(response)),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Work(request) => {
            // Admission was checked above. A board may wait on scans and
            // GitHub for its bound, which must not hold the fence that
            // shutdown and upgrades take.
            drop(shared);
            let work = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .work
                .clone()
                .ok_or_else(|| {
                    ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        "The Work board is unavailable",
                        false,
                    )
                })?;
            let response = work.process(host, request).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
            Ok((ServerResponse::Work(response), Vec::new(), false))
        }
        ClientRequest::WatchDeviceStats => {
            drop(shared);
            let (watch, delivery, proof) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                (
                    state.device_stats.clone(),
                    state.clients.get(&client_id).map(Arc::downgrade),
                    Arc::new(state.proof().clone()),
                )
            };
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, stats) = watch
                .watch(client_id, delivery, proof)
                .map_err(|message| unavailable(&message))?;
            Ok((
                ServerResponse::DeviceStats { revision, stats },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchWork => {
            // Like a board read, the first answer may wait on scans.
            drop(shared);
            let (work, delivery) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                (
                    state.work.clone(),
                    state.clients.get(&client_id).map(Arc::downgrade),
                )
            };
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let work = work.ok_or_else(|| unavailable("The Work board is unavailable"))?;
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, board) = work
                .watch(host, client_id, delivery)
                .map_err(|message| unavailable(&message))?;
            Ok((
                ServerResponse::Work(crate::work::Response::Watching {
                    revision,
                    board: Box::new(board),
                }),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchConversationPullRequests { conversation } => {
            drop(shared);
            let (work, delivery) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                (
                    state.work.clone(),
                    state.clients.get(&client_id).map(Arc::downgrade),
                )
            };
            let unavailable = |message: &str| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            };
            let work = work.ok_or_else(|| unavailable("The Work board is unavailable"))?;
            let delivery =
                delivery.ok_or_else(|| unavailable("This connection cannot be sent updates"))?;
            let (revision, pull_requests) =
                work.watch_conversation(host, client_id, conversation, delivery)?;
            Ok((
                ServerResponse::Work(crate::work::Response::WatchingConversation {
                    revision,
                    pull_requests: Box::new(pull_requests),
                }),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Automation {
            authority,
            operation,
        } => {
            let reply =
                super::automations::service::process_under_control(host, authority, operation)
                    .map_err(super::automations::service::Error::into_protocol)?;
            Ok((ServerResponse::Automation(reply), Vec::new(), false))
        }
        ClientRequest::Command {
            authority,
            operation,
        } => {
            let response = super::commands::manage(host, &authority, operation)
                .unwrap_or_else(crate::commands::Response::Refused);
            Ok((ServerResponse::Command(response), Vec::new(), false))
        }
        ClientRequest::RetiredPermissionReviewer => Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            crate::terminal_ipc::RETIRED_PERMISSION_REVIEWER,
            false,
        )),
        ClientRequest::Agent {
            authority,
            operation,
        } => {
            if matches!(
                &operation,
                crate::agent_execution::Operation::Context {
                    scope: crate::agent_execution::directory::Scope::All,
                    standing: false,
                }
            ) {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .mobile_snapshot_started(client_id, crate::terminal_ipc::MobileWatch::Sessions);
            }
            let peer = matches!(operation, crate::agent_execution::Operation::Hook(_))
                .then(|| {
                    host.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .client_peer_pid(client_id)
                })
                .flatten();
            let reply =
                super::agent_execution::process_request_from_peer(host, authority, operation, peer)
                    .map_err(agent_acceptance_refusal)?;
            Ok((ServerResponse::Agent(reply), Vec::new(), false))
        }
        ClientRequest::ObserveReviewMonitor { update } => {
            update.validate().map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
            let notifications = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .notifications
                .clone()
                .ok_or_else(|| {
                    ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "Notification delivery is unavailable",
                        true,
                    )
                })?;
            notifications
                .observe_review_monitor(update)
                .map_err(|reason| ProtocolError::new(ProtocolErrorCode::QueueFull, reason, true))?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ObserveReviewRequests { observed } => {
            observed.validate().map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
            })?;
            let notifications = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .notifications
                .clone()
                .ok_or_else(|| {
                    ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "Notification delivery is unavailable",
                        true,
                    )
                })?;
            notifications
                .observe_review_requests(observed)
                .map_err(|reason| ProtocolError::new(ProtocolErrorCode::QueueFull, reason, true))?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::WatchNotifications { presence }
        | ClientRequest::NotificationPresence { presence } => {
            crate::instance::validate_window_slot(&presence.window).map_err(|error| {
                ProtocolError::new(ProtocolErrorCode::InvalidRequest, error.to_string(), false)
            })?;
            if let Some(crate::notifications::Target::PullRequest(request)) =
                &presence.focused_target
            {
                request.validate().map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false)
                })?;
            }
            if presence.application == crate::notifications::Application::Ceditor
                && (!presence.sessions.is_empty() || presence.focused.is_some())
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Editor notification windows cannot claim provider sessions",
                    false,
                ));
            }
            if presence.sessions.len() > super::state::MAX_TERMINALS * 2
                || presence
                    .focused
                    .is_some_and(|id| !presence.sessions.contains(&id))
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Invalid notification window ownership",
                    false,
                ));
            }
            if presence.application == crate::notifications::Application::Cagents {
                let (registry, (mut claims, held)) = {
                    let state = host.lock().unwrap_or_else(|p| p.into_inner());
                    state.ensure_retention_available(&presence.sessions)?;
                    (
                        state.execution_registry.clone(),
                        state.partition_notification_sessions(&presence),
                    )
                };
                // The shared control reader spans selection and publication;
                // automatic cleanup takes its writer before reserving an ID.
                // Disconnect is not card closure, so these pins outlive it.
                if let Some(registry) = registry {
                    let internal =
                        |message| ProtocolError::new(ProtocolErrorCode::Internal, message, true);
                    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
                    // Windows republish on any workspace change. Only a new
                    // claim, or a pin that a close removed, needs a write, and
                    // rotating any other would refuse its close in progress.
                    claims.extend(registry.missing_retention_pins(&held).map_err(internal)?);
                    if !claims.is_empty() {
                        registry.pin_window_terminals(&claims).map_err(internal)?;
                    }
                }
                // Missing Registry keeps the old UI delivery behavior. The
                // automatic census separately refuses unknown ownership.
            }
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            // Watch and subsequent focus reports share the same live window
            // identity, even though short control requests use another stream.
            if notification_watch {
                let activation = state.watch_notifications(client_id, presence);
                Ok((
                    ServerResponse::Notifications {
                        snapshot: state.notification_snapshot(),
                    },
                    activation
                        .into_iter()
                        .map(|target| ServerMessage::NotificationActivated { target })
                        .collect(),
                    false,
                ))
            } else {
                state.notification_presence(presence);
                Ok((ServerResponse::Accepted, Vec::new(), false))
            }
        }
        ClientRequest::ReadNotifications => {
            let (published, service_available) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.mobile_snapshot_started(
                    client_id,
                    crate::terminal_ipc::MobileWatch::Notifications,
                );
                (state.notification_snapshot(), state.notifications.is_some())
            };
            Ok((
                ServerResponse::Notifications {
                    snapshot: if service_available {
                        super::notifications::committed_snapshot(published)
                    } else {
                        published
                    },
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::NotificationPreferencesChanged { preferences } => {
            if let Some(notifications) =
                &host.lock().unwrap_or_else(|p| p.into_inner()).notifications
            {
                notifications.reload(preferences);
            }
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SendTestNotification => {
            let answer = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .notifications
                .as_ref()
                .map(|notifications| notifications.test());
            // Admission covers enqueueing the test. Only this connection
            // waits for the desktop to report its outcome.
            drop(shared);
            let outcome = match answer {
                None => crate::notifications::TestOutcome::Unavailable(
                    "this daemon has no notification service".into(),
                ),
                Some(answer) => match answer.recv_timeout(crate::notifications::TEST_TIMEOUT) {
                    Ok(outcome) => outcome,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        crate::notifications::TestOutcome::TimedOut
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        crate::notifications::TestOutcome::Unavailable(
                            "the notification service stopped".into(),
                        )
                    }
                },
            };
            Ok((
                ServerResponse::NotificationTest { outcome },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::SendTestMobileNotification => {
            let relay = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .mobile_relay
                .clone();
            let answer = relay
                .ok_or("The mobile notification worker is unavailable")
                .and_then(|relay| relay.test());
            // Only this caller waits for the test. A slow relay cannot hold
            // admission for shutdown, upgrades or exclusive workspace work.
            drop(shared);
            let outcome = match answer {
                Ok(answer) => match answer.recv_timeout(crate::notifications::TEST_TIMEOUT) {
                    Ok(outcome) => outcome,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        crate::notifications::TestOutcome::TimedOut
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        crate::notifications::TestOutcome::Unavailable(
                            "The mobile notification worker stopped".into(),
                        )
                    }
                },
                Err(message) => crate::notifications::TestOutcome::Unavailable(message.into()),
            };
            Ok((
                ServerResponse::NotificationTest { outcome },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::AcknowledgeNotification { id } => {
            if let Some(notifications) =
                &host.lock().unwrap_or_else(|p| p.into_inner()).notifications
            {
                notifications.acknowledge(id);
            }
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::BuildInfo => Ok((
            ServerResponse::BuildInfo {
                version: crate::version().into(),
            },
            Vec::new(),
            false,
        )),
        ClientRequest::StartupState => Ok((
            ServerResponse::StartupState(
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .startup_state(),
            ),
            Vec::new(),
            false,
        )),
        ClientRequest::DaemonStatus => {
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let status = crate::terminal_ipc::DaemonStatus {
                version: crate::version().into(),
                startup: state.startup_state(),
                shutdown: Some(state.shutdown_state()),
            };
            Ok((ServerResponse::DaemonStatus(status), Vec::new(), false))
        }
        ClientRequest::PrepareUpgrade {
            capability,
            relaunch_agents,
        } => {
            let (terminals, chats) =
                super::state::prepare_upgrade(host, capability, relaunch_agents)?;
            Ok((
                ServerResponse::UpgradePrepared { terminals, chats },
                Vec::new(),
                true,
            ))
        }
        ClientRequest::UpgradeImpact { policy } => {
            let impact = super::state::update::inspect(host, policy, false)?;
            Ok((ServerResponse::UpgradeImpact(impact), Vec::new(), false))
        }
        ClientRequest::PrepareConfirmedUpgrade {
            impact,
            relaunch_agents,
        } => {
            let (current, unsettled) =
                super::state::update::inspect_fenced(host, impact.policy, true)?;
            // A provider still taking in work it accepted, as the last output
            // of a turn the update just interrupted, settles in moments.
            // Nothing is prepared yet: busy asks the update to try again, as
            // it does for any busy source, rather than refuse after it
            // interrupted that turn. Whatever else changed is still refused.
            if !unsettled.is_empty() && impact.preserves_consent(&current) {
                tracing::info!(
                    ?unsettled,
                    "update preparation waits for providers to settle"
                );
                return Err(ProtocolError::daemon_busy());
            }
            let mut current = current;
            current.blockers.extend(unsettled);
            // A carried terminal given input since the update last looked
            // settles it in moments, or when the person lets its program
            // read it. Nothing is prepared yet: busy asks the update to try
            // again, as it does for any busy source, rather than refuse.
            if impact.preserves_consent(&current) && current.settling_terminal_input() {
                tracing::info!("update preparation waits for terminal input to settle");
                let terminals = current
                    .sessions
                    .iter()
                    .filter(|session| session.settles_terminal_input())
                    .map(|session| session.title.as_str())
                    .collect::<Vec<_>>();
                let programs = if terminals.len() == 1 {
                    "its program"
                } else {
                    "their programs"
                };
                return Err(super::state::terminal_input_busy(format!(
                    "Input sent to {} has not reached {programs} yet",
                    terminals.join(", ")
                )));
            }
            if !impact.preserves_consent(&current) || !current.ready() {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Update impact changed or sessions are not ready; review the current update preview",
                    false,
                ));
            }
            let carried = super::state::update::mark_carried_agent_runs(host, &current)?;
            let (terminals, chats) =
                super::state::prepare_preserving_upgrade(host, current.capability, relaunch_agents)
                    .map_err(super::state::confirmed_preparation_refusal)
                    .inspect_err(|_| {
                        super::state::update::clear_carried_agent_runs(host, &carried)
                    })?;
            Ok((
                ServerResponse::UpgradePrepared { terminals, chats },
                Vec::new(),
                true,
            ))
        }
        ClientRequest::ResolveUpgradeChat { source } => {
            let session = super::chat::upgrade_resolution::resolve(host, client_id, &source)?;
            Ok((
                ServerResponse::UpgradeChatResolved { session },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::RefreshAgentActivity { terminal_id } => {
            // Retained on the wire for existing clients; observation is owned
            // by the daemon and this request only reads its current snapshot.
            let state = host.lock().unwrap_or_else(|p| p.into_inner());
            let activity = state
                .surface_handle(client_id, terminal_id)?
                .agent_activity();
            Ok((
                ServerResponse::AgentActivity {
                    terminal_id,
                    activity,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::BeginChatClose { receipt, session } => {
            let journal = super::chat::background_close::journal(host)?;
            let admission = shared
                .as_ref()
                .expect("chat close has shared admission")
                .retain(control_gate(host));
            journal.begin(host, receipt, session, admission, || {
                stream.is_some_and(|stream| request_abandoned(stream, true))
            })?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReadChatClose { receipt } => {
            drop(shared);
            let journal = super::chat::background_close::journal(host)?;
            Ok((
                ServerResponse::ChatCloseOutcome(journal.read(receipt)?),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::AcknowledgeChatClose { receipt } => {
            let journal = super::chat::background_close::journal(host)?;
            journal.acknowledge(receipt)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ChatCloseRetained { session } => {
            super::chat::close_retained_from_pane(host, &session).map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
            })?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ChatLostProcesses { session, end } => {
            let processes =
                super::chat::lost_processes(host, &session, &end).map_err(|message| {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
                })?;
            Ok((
                ServerResponse::ChatLostProcesses { processes },
                Vec::new(),
                false,
            ))
        }
        request @ (ClientRequest::ChatStart { .. }
        | ClientRequest::ChatStartInPane { .. }
        | ClientRequest::ChatResumeDirect { .. }
        | ClientRequest::ChatPrepareResume { .. }
        | ClientRequest::ChatPrepareResumeWithQueue { .. }
        | ClientRequest::ChatPreparePaneResume { .. }
        | ClientRequest::ChatReplaceLocalDraft { .. }
        | ClientRequest::ChatQueueRecipientScope { .. }
        | ClientRequest::ChatReadExitedQueuePage { .. }
        | ClientRequest::ChatReadExitedQueue { .. }
        | ClientRequest::ChatReadRetiredQueueAttestation { .. }
        | ClientRequest::ChatCommitExitedQueue { .. }
        | ClientRequest::ChatRecoverAccount { .. }
        | ClientRequest::ChatPreview { .. }
        | ClientRequest::ChatCandidates { .. }
        | ClientRequest::ChatStartSelected { .. }
        | ClientRequest::ChatAttach { .. }
        | ClientRequest::ChatDetach { .. }
        | ClientRequest::ChatCommand { .. }
        | ClientRequest::ChatDeliver { .. }
        | ClientRequest::ChatVisibility { .. }
        | ClientRequest::ChatHoldsFollowups { .. }
        | ClientRequest::ChatAcknowledge { .. }
        | ClientRequest::ChatRead { .. }
        | ClientRequest::ChatClose { .. }
        | ClientRequest::ChatReturnTerminal { .. }
        | ClientRequest::ChatCommitTerminal { .. }
        | ClientRequest::VerifyChatTerminalHandoff { .. }
        | ClientRequest::ChatList
        | ClientRequest::ChatListPage { .. }
        | ClientRequest::ChatCapacityInspect
        | ClientRequest::ChatCapacitySet { .. }
        | ClientRequest::ChatReleaseInspect { .. }
        | ClientRequest::ChatRelease { .. }) => {
            let response = super::chat::process_admitted(host, client_id, request, &mut shared)?;
            let mut extras = Vec::new();
            if let ServerResponse::ChatAttached { session, .. } = &response {
                // The courier tells a new subscriber the conversation's usage limit.
                super::agent_execution::mailbox::wake(host);
                // A subscriber hears of addresses only as they are learned,
                // so it is told those known already. They only accumulate, so
                // this and a concurrent change may arrive in either order.
                extras.extend(super::chat::agent_addresses(host, session.id));
                extras.extend(super::chat::active_model(host, session.id));
            }
            Ok((response, extras, false))
        }
        ClientRequest::Connect { .. } => Err(ProtocolError::new(
            ProtocolErrorCode::AlreadyConnected,
            "this client stream already completed its handshake",
            false,
        )),
        ClientRequest::List => {
            let terminals = super::state::inventory::list(host, client_id);
            Ok((
                listed_in_one_reply(terminals, LIST_REPLY_LIMIT)?,
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ListPage { after } => {
            let (terminals, complete) =
                super::state::inventory::next_page(host, client_id, after, LIST_PAGE_BYTES)?;
            Ok((
                ServerResponse::ListedPage {
                    terminals,
                    complete,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadTerminalLineage { lineage, source } => {
            let evidence = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .terminal_lineage(lineage, &source)?;
            Ok((ServerResponse::TerminalLineage(evidence), Vec::new(), false))
        }
        ClientRequest::ListResidentTerminals => {
            let (terminals, transcripts) = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .resident_terminals();
            Ok((
                resident_in_one_reply(
                    ServerResponse::ResidentTerminals {
                        terminals,
                        transcripts,
                    },
                    LIST_REPLY_LIMIT,
                )?,
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchMobile { topic } => {
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .watch_mobile(client_id, topic)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::RegisterMobileBridge(endpoints) => {
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .register_mobile_bridge(client_id, endpoints);
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReadMobileBridges { include_endpoints } => {
            let (count, endpoints) = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .mobile_bridges(client_id, include_endpoints);
            Ok((
                ServerResponse::MobileBridges { count, endpoints },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::WatchTerminals => {
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .watch_terminals(client_id);
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::WatchWorkspaceModel => {
            let (model, closed) = super::workspace::subscriber_snapshot(host, Some(client_id))?;
            Ok((
                ServerResponse::WorkspaceSnapshot { model, closed },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceModel => {
            let model = super::workspace::snapshot(host, None)?;
            Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
        }
        ClientRequest::ReadCapturedTerminalRemovalBasis { capture } => {
            let writer = super::workspace::writer(host)?;
            let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
            let admission = registry
                .source_admission()
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
            admission
                .validate(&capture)
                .map_err(|_| source_cleanup_conflict())?;
            let crate::model::CardKind::Terminal(source) = &capture.before.kind else {
                return Err(source_cleanup_conflict());
            };
            let basis = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_removal_basis_for(source, source_cleanup_conflict)?;
            Ok((
                ServerResponse::TerminalRemovalBasis(basis),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadTerminalRemovalBasis { source } => {
            let basis = host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .terminal_removal_basis(&source)?;
            Ok((
                ServerResponse::TerminalRemovalBasis(basis),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceMetadata { query } => {
            let metadata = super::workspace::metadata(host, Some(client_id), query)?;
            Ok((
                ServerResponse::WorkspaceMetadata(metadata),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceSnapshot => {
            let (model, closed) = super::workspace::subscriber_snapshot(host, None)?;
            Ok((
                ServerResponse::WorkspaceSnapshot { model, closed },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ReadWorkspaceView { scope } => {
            let (view, sequence) = super::workspace::view(host, &scope)?;
            Ok((
                ServerResponse::WorkspaceView { view, sequence },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::ApplyWorkspaceEdit { edit } => {
            #[cfg(debug_assertions)]
            if matches!(
                edit,
                crate::workspace_model::ModelEdit::OpenProject { .. }
                    | crate::workspace_model::ModelEdit::ReopenProject { .. }
            ) {
                super::fixture_hold::hold_project_open();
            }
            let receipt = match edit {
                edit @ (crate::workspace_model::ModelEdit::OpenProject { .. }
                | crate::workspace_model::ModelEdit::ReopenProject { .. }) => {
                    super::workspace::open_project(host, client_id, edit, || {
                        stream.is_some_and(|stream| request_abandoned(stream, false))
                    })?
                }
                edit => super::workspace::edit_delta(host, client_id, edit)?,
            };
            crate::daemon::wake();
            Ok((ServerResponse::WorkspaceEdit(receipt), Vec::new(), false))
        }
        ClientRequest::MovePane {
            pane,
            destination,
            operation,
        } => {
            let moved = super::workspace::move_pane(host, client_id, pane, destination, operation)?;
            crate::daemon::wake();
            Ok((ServerResponse::PaneMoved(moved), Vec::new(), false))
        }
        ClientRequest::Rename { target, name } => {
            let renamed = super::workspace::rename(host, client_id, target, &name)?;
            crate::daemon::wake();
            Ok((ServerResponse::Renamed(renamed), Vec::new(), false))
        }
        ClientRequest::Browser(crate::browser_agent::Request::Relay) => {
            let socket = take_relay_socket(stream)?;
            super::browser_cdp::relay(host, socket)
                .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
            Ok((
                ServerResponse::Browser(crate::browser_agent::Reply::Relaying),
                Vec::new(),
                false,
            ))
        }
        ClientRequest::Browser(request) => {
            let reply = super::workspace::browser(host, client_id, request)?;
            crate::daemon::wake();
            Ok((ServerResponse::Browser(reply), Vec::new(), false))
        }
        ClientRequest::EditWorkspaceModel { edit } => {
            let model = super::workspace::edit(host, client_id, edit)?;
            crate::daemon::wake();
            Ok((ServerResponse::WorkspaceModel { model }, Vec::new(), false))
        }
        ClientRequest::ReserveTerminalIds => {
            let internal = |error| ProtocolError::new(ProtocolErrorCode::Internal, error, true);
            let registry = super::agent_execution::registry(host).map_err(internal)?;
            let ids = registry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserve_terminal_ids()
                .map_err(internal)?;
            Ok((ServerResponse::TerminalIdsReserved(ids), Vec::new(), false))
        }
        request @ (ClientRequest::Spawn { .. } | ClientRequest::SpawnTerminalRetry { .. }) => {
            let (session, options, retry) = match request {
                ClientRequest::Spawn { session, options } => (session, options, None),
                ClientRequest::SpawnTerminalRetry {
                    capture,
                    session,
                    options,
                } => (session, options, Some(capture)),
                _ => unreachable!(),
            };
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %session.id);
            let terminal = if let Some(capture) = retry {
                super::state::spawn_terminal_retry(host, client_id, session, options, &capture)?
            } else {
                spawn_terminal(host, client_id, session, options)?
            };
            HostState::announce_created(host, client_id, terminal.session.id);
            let snapshot = super::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
            let mut extras = snapshot
                .map(|snapshot| ServerMessage::Snapshot {
                    terminal_id: terminal.session.id,
                    snapshot,
                })
                .into_iter()
                .collect::<Vec<_>>();
            extras.push(ServerMessage::Synchronized {
                terminal_id: terminal.session.id,
                generation: terminal.generation,
                event_sequence: terminal.event_sequence,
            });
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_reply_ready", terminal = %terminal.session.id);
            Ok((ServerResponse::Spawned { terminal }, extras, false))
        }
        ClientRequest::RetryPendingTerminalSave { pane, terminal_id } => {
            super::state::retry_pending_terminal_save(host, pane, terminal_id)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::CompletePendingTerminal {
            pane,
            terminal_id,
            options,
        } => {
            tracing::debug!(target: "cagents::pane_open", stage = "spawn_received", terminal = %terminal_id);
            let terminal = super::state::spawn_pending_terminal(
                host,
                client_id,
                pane,
                terminal_id,
                options,
                transcript,
            )?;
            HostState::announce_created(host, client_id, terminal.session.id);
            let snapshot = super::state::client_snapshot(host, client_id, terminal.session.id, 0)?;
            let mut extras = snapshot
                .map(|snapshot| ServerMessage::Snapshot {
                    terminal_id: terminal.session.id,
                    snapshot,
                })
                .into_iter()
                .collect::<Vec<_>>();
            extras.push(ServerMessage::Synchronized {
                terminal_id: terminal.session.id,
                generation: terminal.generation,
                event_sequence: terminal.event_sequence,
            });
            Ok((ServerResponse::Spawned { terminal }, extras, false))
        }
        ClientRequest::Attach {
            terminal_id,
            after_generation,
            after_event_sequence,
        } => attach_terminal_for_replay(
            host,
            client_id,
            terminal_id,
            after_generation,
            after_event_sequence,
            None,
        ),
        ClientRequest::Detach { terminal_id } => {
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .detach(client_id, terminal_id)?;
            Ok((ServerResponse::Detached, Vec::new(), false))
        }
        ClientRequest::Input { terminal_id, bytes } => {
            if bytes.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal input exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .surface_handle(client_id, terminal_id)?;
            handle.input(bytes).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Paste {
            terminal_id,
            text,
            origin,
        } => {
            if text.len() > MAX_INPUT_BYTES {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal paste exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .surface_handle(client_id, terminal_id)?;
            handle.paste(text, origin).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Key { terminal_id, input } => {
            if input
                .text
                .as_ref()
                .is_some_and(|text| text.len() > MAX_INPUT_BYTES)
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    format!("terminal key text exceeds the {MAX_INPUT_BYTES}-byte limit"),
                    false,
                ));
            }
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .surface_handle(client_id, terminal_id)?;
            handle.key(input).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Mouse { terminal_id, input } => {
            if !input.x.is_finite()
                || !input.y.is_finite()
                || input.x < 0.0
                || input.y < 0.0
                || input.screen_width == 0
                || input.screen_height == 0
                || input.cell_width == 0
                || input.cell_height == 0
                || input.screen_width > 65_536
                || input.screen_height > 65_536
                || input.cell_width > 4096
                || input.cell_height > 4096
                || input.x > input.screen_width as f32
                || input.y > input.screen_height as f32
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal mouse coordinates or dimensions are outside supported bounds",
                    false,
                ));
            }
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .surface_handle(client_id, terminal_id)?;
            handle.mouse(input).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Focus {
            terminal_id,
            focused,
        } => {
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .focus_client(client_id, terminal_id, focused)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SetTheme { terminal_id, theme } => {
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .history_handle(client_id, terminal_id)?;
            handle.set_theme(theme).map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SearchTerminal {
            terminal_id,
            request,
            query,
            case_sensitive,
        } => {
            if query.len() > 4096 {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Terminal search query is too long",
                    false,
                ));
            }
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .history_handle(client_id, terminal_id)?;
            handle
                .search_for(Some(client_id), request, query, case_sensitive)
                .map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ClearTerminalScrollback { terminal_id } => {
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .history_handle(client_id, terminal_id)?;
            #[cfg(feature = "development")]
            if reply_fixture::refuse_clear_scrollback() {
                return Err(send_error(crate::terminal::TerminalSendError::Full));
            }
            handle.clear_scrollback().map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::CopyTerminalSelection {
            terminal_id,
            request,
            selection,
        } => {
            let handle = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .history_handle(client_id, terminal_id)?;
            handle
                .copy_selection(request, selection)
                .map_err(send_error)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Scroll {
            terminal_id,
            scroll,
        } => {
            if matches!(
                scroll,
                TerminalScroll::Lines(delta) if !(-1_000_000..=1_000_000).contains(&delta)
            ) {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal scroll delta is outside supported bounds",
                    false,
                ));
            }
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .scroll_client(client_id, terminal_id, scroll)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Resize { terminal_id, size } => {
            if size.columns == 0
                || size.rows == 0
                || size.columns > 1000
                || size.rows > 500
                || size.cell_width_px == 0
                || size.cell_height_px == 0
                || size.cell_width_px > 4096
                || size.cell_height_px > 4096
            {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "terminal dimensions are outside supported bounds",
                    false,
                ));
            }
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .resize_client(client_id, terminal_id, size.into())?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::SetVisibility {
            terminal_id,
            visibility,
        } => {
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_visibility(client_id, terminal_id, visibility)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Hibernate { terminal_id } => {
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_visibility(client_id, terminal_id, TerminalVisibility::Hibernated)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Resume {
            terminal_id,
            visible,
        } => {
            let visibility = if visible {
                TerminalVisibility::Visible
            } else {
                TerminalVisibility::Hidden
            };
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .set_visibility(client_id, terminal_id, visibility)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::Snapshot {
            terminal_id,
            after_generation,
        } => {
            let snapshot =
                super::state::client_snapshot(host, client_id, terminal_id, after_generation)?;
            Ok((
                ServerResponse::Snapshot {
                    terminal_id,
                    snapshot,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::TerminalAcknowledge { terminal_id, epoch } => {
            host.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .acknowledge_output(client_id, terminal_id, epoch)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::AcknowledgeRedraw {
            terminal_id,
            generation,
        } => {
            super::state::acknowledge_redraw(host, client_id, terminal_id, generation)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ShutdownTerminal { terminal_id } => {
            let (handle, source) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                state.ensure_retention_available(&[terminal_id])?;
                (
                    state.history_handle(client_id, terminal_id)?,
                    state.terminals[&terminal_id].session.clone(),
                )
            };
            let paired = terminal_close_pair(host, terminal_id, &handle)?;
            let pin = retention_pin_generation(host, terminal_id);
            drop(shared);
            let close = reserve_terminal_close(
                host,
                terminal_id,
                &handle,
                &source,
                paired.as_ref(),
                pin,
                None,
            )?;
            // Explicit shutdown permits active work, but still needs the same
            // inspected family cleanup proof as a checked close. A plain worker
            // hangup/join cannot certify release of its original holder.
            match handle.close_checked(true) {
                crate::terminal_ipc::TerminalCloseResult::Closed => {}
                crate::terminal_ipc::TerminalCloseResult::Active => {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        "Terminal process cleanup remains unconfirmed; its original owner is retained",
                        true,
                    ));
                }
                crate::terminal_ipc::TerminalCloseResult::Unknown(detail) => {
                    return Err(ProtocolError::new(
                        ProtocolErrorCode::TerminalUnavailable,
                        detail,
                        true,
                    ));
                }
            }
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .close_terminal_attention(terminal_id, Some(&handle));
            if let Some(paired) = paired {
                super::chat::close_terminal_actor(host, terminal_id, &paired)?;
            }
            finish_terminal_close(host, close)?;
            Ok((ServerResponse::Accepted, Vec::new(), false))
        }
        ClientRequest::ReleaseCompletedTerminal {
            session,
            allow_active,
        } => {
            let reported_end = matches!(
                session.continuity,
                crate::model::TerminalContinuity::Exited { .. }
                    | crate::model::TerminalContinuity::RelaunchAvailable {
                        last_exit: Some(_),
                        ..
                    }
            );
            // A failed shared pane can still name its previously observed
            // worker even though it never received an exit status. Allow
            // that exact source to recheck a status-less cleanup.
            let captured_recheck =
                !allow_active && cleanup_source.is_some() && cleanup_capture.is_some();
            if !reported_end && !captured_recheck {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Only an ended terminal result may be retired",
                    false,
                ));
            }
            let (handle, paired, source) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_cleanup_source(&state, cleanup_source.as_ref())?;
                state.ensure_retention_available(&[session.id])?;
                let handle = match state.terminals.get(&session.id) {
                    None => {
                        return Err(ProtocolError::new(
                            ProtocolErrorCode::TerminalUnavailable,
                            "The completed terminal is no longer available; absence does not confirm cleanup",
                            true,
                        ));
                    }
                    Some(record)
                        if record.session.launch == session.launch
                            && if reported_end {
                                record.handle.awaiting_natural_cleanup()
                                    || record.handle.is_completed()
                            } else {
                                session.continuity.can_resume_live(state.proof())
                                    && record.handle.observed_exit_without_status()
                            } =>
                    {
                        record.handle.clone()
                    }
                    Some(_) => {
                        return Err(ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "The terminal changed or still owns work; nothing was closed",
                            false,
                        ));
                    }
                };
                let paired = state.chats.get(&session.id).map(|record| {
                    if !record.paired_terminal.as_ref().is_some_and(|expected| {
                        handle.same_worker(expected)
                    }) || (record.session.launch.provider != crate::agent::Provider::Codex
                        && !record.owns_execution_console())
                        || !record.session.terminal.as_ref().is_some_and(|terminal| {
                            terminal.id == session.id && terminal.launch == session.launch
                        })
                    {
                        return Err(ProtocolError::new(ProtocolErrorCode::InvalidRequest,
                            "The completed terminal no longer identifies its native conversation", false));
                    }
                    Ok(record.handle.clone())
                }).transpose()?;
                (handle, paired, state.terminals[&session.id].session.clone())
            };
            let pin = retention_pin_generation(host, session.id);
            if paired.as_ref().is_some_and(|handle| handle.owns_work()) && !allow_active {
                return Ok((
                    ServerResponse::TerminalCloseChecked {
                        terminal_id: session.id,
                        outcome: crate::terminal_ipc::TerminalCloseResult::Active,
                    },
                    Vec::new(),
                    false,
                ));
            }
            drop(shared);
            let close = reserve_terminal_close(
                host,
                session.id,
                &handle,
                &source,
                paired.as_ref(),
                pin,
                cleanup_capture.as_ref(),
            )?;
            // A pane can record its root's exit before terminal cleanup is
            // confirmed. Recheck that exact result before touching its actor.
            if let Err(detail) = handle.confirm_retained_cleanup(close.deadline) {
                return Ok((
                    ServerResponse::TerminalCloseChecked {
                        terminal_id: session.id,
                        outcome: crate::terminal_ipc::TerminalCloseResult::Unknown(detail),
                    },
                    Vec::new(),
                    false,
                ));
            }
            if let Some(paired) = paired {
                super::chat::close_terminal_actor(host, session.id, &paired)?;
            }
            handle.shutdown().map_err(send_error)?;
            host.lock()
                .unwrap_or_else(|p| p.into_inner())
                .close_terminal_attention(session.id, Some(&handle));
            finish_terminal_close(host, close)?;
            Ok((
                ServerResponse::TerminalCloseChecked {
                    terminal_id: session.id,
                    outcome: crate::terminal_ipc::TerminalCloseResult::Closed,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::CloseTerminalChecked {
            terminal_id,
            allow_active,
        } => {
            let (handle, source) = {
                let state = host.lock().unwrap_or_else(|p| p.into_inner());
                validate_cleanup_source(&state, cleanup_source.as_ref())?;
                state.ensure_retention_available(&[terminal_id])?;
                (
                    if inventory_close && cleanup_source.is_some() {
                        // The exact source was verified under this lock. A
                        // bulk close has no presentation subscription.
                        state.terminals[&terminal_id].handle.clone()
                    } else {
                        state.history_handle(client_id, terminal_id)?
                    },
                    state.terminals[&terminal_id].session.clone(),
                )
            };
            let paired = terminal_close_pair(host, terminal_id, &handle)?;
            let pin = retention_pin_generation(host, terminal_id);
            drop(shared);
            let mut close = reserve_terminal_close(
                host,
                terminal_id,
                &handle,
                &source,
                paired.as_ref(),
                pin,
                cleanup_capture.as_ref(),
            )?;
            let outcome = if cleanup_source.is_some()
                && !allow_active
                && paired.as_ref().is_some_and(|actor| actor.owns_work())
            {
                crate::terminal_ipc::TerminalCloseResult::Active
            } else {
                handle.close_checked(allow_active)
            };
            if outcome == crate::terminal_ipc::TerminalCloseResult::Closed {
                host.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .close_terminal_attention(terminal_id, Some(&handle));
                if let Some(paired) = paired {
                    super::chat::close_terminal_actor(host, terminal_id, &paired)?;
                }
                finish_terminal_close(host, close)?;
            } else if outcome == crate::terminal_ipc::TerminalCloseResult::Active {
                let removed = {
                    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
                    if state
                        .terminal_retirements
                        .get(&terminal_id)
                        .is_some_and(|entry| entry.ticket == close.ticket)
                    {
                        state.inventory_changed();
                        let removed = state.terminal_retirements.remove(&terminal_id);
                        if let Some(previous) = close.previous.take() {
                            state.terminal_retirements.insert(terminal_id, previous);
                        }
                        removed
                    } else {
                        None
                    }
                };
                drop(removed);
            }
            Ok((
                ServerResponse::TerminalCloseChecked {
                    terminal_id,
                    outcome,
                },
                Vec::new(),
                false,
            ))
        }
        ClientRequest::CloseTerminalSource { .. } => unreachable!("source close normalized above"),
        ClientRequest::Shutdown => {
            let outcome = host
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .shutdown(
                    ShutdownOperation::Stop {
                        require_empty: false,
                        expected_generation: None,
                    },
                    Instant::now(),
                );
            if matches!(outcome, ShutdownOutcome::Accepted { .. }) {
                Ok((ServerResponse::ShutdownAccepted, Vec::new(), true))
            } else {
                Ok((ServerResponse::ShutdownOutcome(outcome), Vec::new(), false))
            }
        }
        ClientRequest::ShutdownV1 { version, operation } => {
            if version != SHUTDOWN_VERSION {
                return Err(ProtocolError::new(
                    ProtocolErrorCode::UnsupportedVersion,
                    format!(
                        "shutdown version {version} is unsupported; expected {SHUTDOWN_VERSION}"
                    ),
                    false,
                ));
            }
            let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let outcome = if matches!(operation, ShutdownOperation::Preflight) {
                match state.shutdown_preflight(Instant::now()) {
                    Ok(preflight) => {
                        return Ok((
                            ServerResponse::ShutdownPreflight(preflight),
                            Vec::new(),
                            false,
                        ));
                    }
                    Err(outcome) => outcome,
                }
            } else {
                state.shutdown(operation, Instant::now())
            };
            let shutdown = matches!(outcome, ShutdownOutcome::Accepted { .. });
            Ok((
                ServerResponse::ShutdownOutcome(outcome),
                Vec::new(),
                shutdown,
            ))
        }
    }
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

fn prepare_resume(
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
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let allowed_during_exit = state.ordinary_exit_cleanup_pending()
            || (cursors.is_empty() && state.ordinary_exit_admitted());
        if state.shutting_down && !allowed_during_exit {
            // A refused Connect has admitted no mutations or uncertain writes.
            // The exact proof validation retains its permanent identity refusal.
            let mut failure = ProtocolError::daemon_shutdown_committed();
            failure.retryable = true;
            return Err(failure);
        }
    }
    #[cfg(target_os = "macos")]
    if !cursors.is_empty()
        && host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .has_parked_update()
    {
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
    host.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .proof()
        .clone()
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
