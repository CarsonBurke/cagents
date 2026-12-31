use std::{
    cell::LazyCell,
    io::{self, Read, Write},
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
        ClientEnvelope, ClientRequest, DAEMON_DRAINING, FrameCodec, FrameError, LIST_PAGE_BYTES,
        MAX_CLIENT_FRAME_BYTES, MAX_FRAME_BYTES, MAX_INPUT_BYTES, MAX_RESUME_TERMINALS,
        PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode, ResumeCursor, SHUTDOWN_VERSION,
        ServerEnvelope, ServerEnvelopeRef, ServerMessage, ServerResponse, ShutdownOperation,
        ShutdownOutcome, TerminalDescriptor, TerminalScroll, TerminalSnapshot, TerminalVisibility,
        WireTerminalEvent,
        any_version::{First, read_first},
        capabilities::{Capabilities, Capability, Hello, Trailer},
        named::Frame as RequestFrame,
        validate_proof,
    },
};

use super::{
    control_gate::{self, ControlGate, Exclusive, Shared, WaitFailure},
    delivery::DeliveryQueue,
    parting,
    state::{
        ClientId, DescriptorProjection, HostState, SharedHost, resolve_current_transcript,
        send_error, spawn_terminal,
    },
    taking_up::Needs,
};

pub(super) mod older_clients;
use older_clients::{is_cli_peer, older_client};

mod abandonment;
pub(super) mod any_version;
mod device_files;
mod dispatch;
use dispatch::process_admitted_request;
#[cfg(test)]
pub(in crate::host) use dispatch::terminals::type_in;
mod named;
#[cfg(test)]
pub(in crate::host) use named::ask_fixture;
mod own_admission;
mod project_sessions;
pub(in crate::host) use project_sessions::{close_worktree_sessions, worktree_sessions};
#[cfg(any(test, feature = "development"))]
mod reply_fixture;
#[cfg(feature = "development")]
pub(super) use reply_fixture::refuse_chat_cache_read;
mod terminal_recovery;
mod terminal_retained_close;
mod worktree_creation;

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
    stream: &'a UnixStream,
    deadline: Instant,
}

impl Read for HandshakeReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let timeout = remaining_handshake_timeout(self.deadline, Instant::now())?;
        let mut stream = self.stream;
        stream.set_read_timeout(Some(timeout))?;
        stream.read(buffer)
    }
}

fn read_handshake_frame(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<Option<First<Hello<ClientEnvelope>>>, FrameError> {
    read_first(
        &mut HandshakeReader { stream, deadline },
        MAX_CLIENT_FRAME_BYTES,
        // Read as every later one of the connection is: in the protocol the
        // frame begins with.
        |payload| {
            let (protocol, _) = postcard::take_from_bytes::<u16>(payload)?;
            crate::terminal_ipc::decoding_from(protocol, || Hello::decode(payload))
        },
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

/// A frame in another protocol than its connection's, or one never served.
fn unsupported(version: u16, protocol: Option<u16>) -> ProtocolError {
    let expected = protocol.unwrap_or(PROTOCOL_VERSION);
    ProtocolError::new(
        ProtocolErrorCode::UnsupportedVersion,
        format!("protocol version {version} is unsupported; expected {expected}"),
        false,
    )
}

/// Whether the peer process runs the `cagents` CLI, the only client this
/// daemon serves from before `OLDEST_PROTOCOL`.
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
    serve_connection_inner(
        stream,
        client_id,
        host,
        |host, client, request, _, _| handle(host, client, request).map_err(WireFailure::from),
        |_| false,
        // A named request wouldn't reach `handle`, which is to see what is typed.
        Some(Capability::TerminalTyping),
    );
}

#[cfg(test)]
pub(in crate::host) fn serve_with_handler(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
    handle: impl Fn(
        &SharedHost,
        ClientId,
        ClientRequest,
    ) -> Result<(ServerResponse, Vec<ServerMessage>, bool), ProtocolError>,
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
        #[cfg(test)]
        None,
    );
}

/// Serve a stream owned by an in-process unit test's private fixture. The
/// kernel peer must be the test process itself to act as the synthetic user.
#[cfg(test)]
pub(in crate::host) fn serve_fixture_user(
    stream: UnixStream,
    client_id: ClientId,
    host: SharedHost,
) {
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
        None,
    );
}

/// Who is at the other end of a connection.
struct Peer {
    pid: Option<u32>,
    /// The person, typing in a shell they opened in one of this daemon's
    /// terminals.
    person_shell: bool,
    /// Whether it is a hosted session's process, which may do only what that
    /// session's authority allows.
    requires_session_authority: bool,
}

/// Finds out who a connection is and keeps that for all its requests.
fn record_peer(
    host: &SharedHost,
    client_id: ClientId,
    reader: &UnixStream,
    #[cfg(test)] fixture_user: &impl Fn(crate::daemon::PeerCredentials) -> bool,
) -> Peer {
    // After the first frame, Darwin's peer PID names the process that
    // actually used the socket. Keep the connection's restriction
    // through every subsequent request, even if its peer reparents.
    let peer = crate::daemon::peer_credentials(reader)
        .ok()
        .filter(|peer| peer.uid == crate::daemon::current_uid() && peer.pid > 0);
    let mut requires_session_authority = peer.is_none_or(|peer| {
        #[cfg(test)]
        if fixture_user(peer) {
            return false;
        }
        crate::daemon::peer_requires_session_authority(reader, peer)
    });
    let process = peer
        .filter(|_| requires_session_authority)
        .and_then(|peer| crate::daemon::peer_process(reader, peer).ok());
    // A process in one of the daemon's terminals is the person's
    // when they typed it in a shell they opened, with no agent CLI
    // between: it acts for them, as in a terminal outside cagents.
    let presenter = peer
        .filter(|_| requires_session_authority)
        .and_then(|peer| super::agent_execution::presenter::observe(host, reader, peer));
    let person_shell = presenter.as_ref().is_some_and(|presenter| presenter.person);
    if person_shell {
        requires_session_authority = false;
    }
    let pid = peer.map(|peer| peer.pid);
    let confinement = peer.map(|peer| crate::daemon::socket_peer_confinement(reader, peer));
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
    if host.watchers().contains_client(client_id) {
        host.client_standing().record_peer(
            client_id,
            pid,
            process,
            requires_session_authority,
            unconfined,
            presenter,
        );
    }
    Peer {
        pid,
        person_shell,
        requires_session_authority,
    }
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
    #[cfg(test)] withheld: Option<Capability>,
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
    // older one this daemon still serves (see `older_clients`).
    let mut protocol = None;
    let mut older = None;
    let mut negotiated = Capabilities::default();
    let mut person_shell = false;
    // Whether the client's program may run in a session that isn't there yet.
    let mut unplaced = false;
    let mut pending_transcript = None;
    #[cfg(feature = "development")]
    let mut fixture_peer = None;
    loop {
        let (envelope, offer, expected_device, positions_from) = if connected {
            // An older CLI's requests are read as it encoded them; see
            // `REQUEST_FIELDS_DECODED_WITHOUT`.
            let frame =
                crate::terminal_ipc::decoding_from(protocol.unwrap_or(PROTOCOL_VERSION), || {
                    codec.read_decoding(&mut reader, RequestFrame::decode)
                });
            match frame {
                Ok(Some(RequestFrame::Baseline(envelope))) => (envelope, Ok(None), None, None),
                Ok(Some(RequestFrame::Named(frame))) => {
                    if protocol != Some(frame.version) {
                        let error = unsupported(frame.version, protocol);
                        let _ = push_error(&delivery, &host, frame.request_id, error);
                        break;
                    }
                    let Some(in_hand) = delivery.take() else {
                        break;
                    };
                    let _request = parting::carry_out(in_hand);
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
            let Hello {
                envelope,
                capabilities,
                device_id,
                turn,
            } = match read_handshake_frame(&reader, handshake_deadline) {
                Ok(Some(First::Ordinary(hello))) => hello,
                Ok(Some(First::Ask(ask))) => {
                    delivery.mute();
                    let peer = LazyCell::new(|| {
                        record_peer(
                            &host,
                            client_id,
                            &reader,
                            #[cfg(test)]
                            &fixture_user,
                        )
                    });
                    any_version::serve(&host, client_id, &reader, ask, &peer);
                    break;
                }
                _ => break,
            };
            (envelope, capabilities, device_id, turn)
        };
        // Until this round ends, the frame counts as in hand.
        let Some(in_hand) = delivery.take() else {
            break;
        };
        let carrying_out = parting::carry_out(in_hand);
        if protocol.is_none() {
            let starting = !host.lifecycle().taking_up().is_open();
            let peer = record_peer(
                &host,
                client_id,
                &reader,
                #[cfg(test)]
                &fixture_user,
            );
            person_shell = peer.person_shell;
            unplaced = starting && (peer.requires_session_authority || peer.person_shell);
            #[cfg(feature = "development")]
            {
                fixture_peer = peer.pid;
            }
            older = older_client(envelope.version)
                .filter(|client| !client.only_cli() || peer.pid.is_some_and(peer_runs_cli));
            if let Some(client) = older {
                delivery.speak_older(client);
            }
            if older.is_some() || envelope.version == PROTOCOL_VERSION {
                protocol = Some(envelope.version);
            }
        }
        if protocol != Some(envelope.version) {
            let error = unsupported(envelope.version, protocol);
            let told = push_error(&delivery, &host, envelope.request_id, error);
            // A newer client that still speaks this protocol greets once more
            // in it: see `client_session::Greeting`.
            if protocol.is_none() && envelope.version > PROTOCOL_VERSION && told.is_ok() {
                continue;
            }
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
                mut resume,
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
            let taking_up = host.lifecycle().taking_up();
            let admitted = if unplaced {
                taking_up.wait_for(&host, Needs::Everything)
            } else {
                taking_up.admit_resume(&host, &resume)
            };
            if let Err(error) = admitted {
                let _ = push_error(&delivery, &host, envelope.request_id, error);
                break;
            }
            if unplaced {
                // What it may do goes by the session it runs in.
                person_shell = record_peer(
                    &host,
                    client_id,
                    &reader,
                    #[cfg(test)]
                    &fixture_user,
                )
                .person_shell;
            }
            // An earlier turn counted these events, and this one's start over.
            if positions_from.is_some_and(|turn| Some(turn) != host.turn()) {
                for cursor in &mut resume {
                    cursor.event_sequence = 0;
                }
            }
            // A client that resumes is answered only what it goes on with.
            let resumable = Capabilities::only(Capability::DeviceIdentity)
                .with(Capability::DaemonLeaving)
                .with(Capability::TerminalTyping);
            let capabilities = if resume.is_empty() {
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
                offer.map(|offer| {
                    let agreed = Capabilities::supported().intersect(offer);
                    older.map_or(agreed, |client| client.may_name(agreed))
                })
            } else {
                // Any offer shows that the client reads what follows a reply.
                offer.ok().flatten().map(|offer| resumable.intersect(offer))
            };
            #[cfg(test)]
            let capabilities = capabilities
                .map(|agreed| withheld.map_or(agreed, |capability| agreed.without(capability)));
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
                Trailer {
                    capabilities,
                    device_id,
                    turn: host.turn(),
                }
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
            host.client_standing().admit(client_id);
            negotiated = answer.map(|answer| answer.capabilities).unwrap_or_default();
            if negotiated.contains(Capability::DaemonLeaving) {
                delivery.knows_last_word();
            }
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

        if let Err(error) = host.lifecycle().taking_up().admit(&host, &envelope.request) {
            if push_error(&delivery, &host, envelope.request_id, error).is_err() {
                break;
            }
            continue;
        }

        if let ClientRequest::Automation { operation, .. } = &envelope.request
            && let Err(error) =
                named::automations::refuse_unknown_change(&host, operation, Capabilities::default())
        {
            if push_error(&delivery, &host, envelope.request_id, error).is_err() {
                break;
            }
            continue;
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
        let hold = match &request {
            ClientRequest::Attach { .. } => Some(delivery.replay_hold()),
            ClientRequest::ChatAttach { .. }
            | ClientRequest::ChatStart { .. }
            | ClientRequest::ChatStartInPane { .. }
            | ClientRequest::ChatStartSelected { .. }
            | ClientRequest::ChatResumeDirect { .. }
            | ClientRequest::ChatRecoverAccount { .. } => Some(delivery.chat_attach_hold()),
            _ => None,
        };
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
        let mut peer_request = (!matches!(
            &request,
            ClientRequest::PeerChallenge | ClientRequest::PeerAuthenticate { .. }
        ))
        .then(|| super::device_trust::begin_request(&host, client_id, &delivery))
        .flatten();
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
                let (response, hook_claim) = match response.into() {
                    Answer::Now(response) => (response, None),
                    Answer::HookReply { response, claim } => (response, Some(claim)),
                    Answer::Later(unanswered) => {
                        answer_later(
                            &host,
                            client_id,
                            &delivery,
                            request_id,
                            unanswered,
                            peer_request.take(),
                        );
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
                            if push_error(&delivery, &host, request_id, error).is_err()
                                || peer_request
                                    .take()
                                    .is_some_and(super::device_trust::InFlightRequest::finish)
                            {
                                break;
                            }
                            continue;
                        }
                    },
                    crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::Automation(
                        reply,
                    )) => {
                        match named::automations::changes_known_to(Capabilities::default(), reply) {
                            Ok(reply) => ServerResponse::Automation(reply).into(),
                            Err(error) => {
                                if push_error(&delivery, &host, request_id, error).is_err()
                                    || peer_request
                                        .take()
                                        .is_some_and(super::device_trust::InFlightRequest::finish)
                                {
                                    break;
                                }
                                continue;
                            }
                        }
                    }
                    response => response,
                };
                if shutdown {
                    // Before the answer, since whoever has it may end the
                    // daemon at once.
                    host.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .stay_away();
                }
                let (response_failed, flushed) = if hook_claim.is_some() {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    let outbound =
                        super::delivery::Outbound::response(&proof, request_id, response)
                            .with_flush_notify(tx);
                    (delivery.push(outbound).is_err(), Some(rx))
                } else {
                    (
                        push_response(&delivery, &proof, request_id, response).is_err(),
                        None,
                    )
                };
                if let Some(claim) = hook_claim {
                    let delivered =
                        !response_failed && flushed.and_then(|rx| rx.recv().ok()).unwrap_or(false);
                    let outcome = if delivered {
                        super::model::ClaimOutcome::KeepDelivered
                    } else {
                        super::model::ClaimOutcome::ReturnPending
                    };
                    super::agent_execution::mailbox::settle_hook_claim(&host, claim, outcome);
                }
                if shutdown {
                    // It is answered before the daemon says its last word.
                    drop(carrying_out);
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
        drop(hold);
        if peer_request
            .take()
            .is_some_and(super::device_trust::InFlightRequest::finish)
        {
            break;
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
    // The CLI qualifies this command for the selected device. Other requests
    // can come from remote native panes that would show a local command.
    let message = if matches!(
        request,
        Some(ClientRequest::Shutdown | ClientRequest::ShutdownV1 { .. })
    ) {
        format!("{DAEMON_DRAINING} Run `cagents daemon status` to check progress.")
    } else {
        DAEMON_DRAINING.to_owned()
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
    /// A terminal hook reply carrying a mailbox delivery claim that must be
    /// settled once the wire frame flushes (or fails to flush).
    HookReply {
        response: crate::terminal_ipc::PreparedResponse,
        claim: super::model::ConversationClaim,
    },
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
    started: Instant,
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

/// What a close has at least once its terminal ended, however much of
/// CLOSE_FENCE_BUDGET that took: a slow end is no sign that anything is busy.
const CLOSE_FINISH_BUDGET: Duration = Duration::from_secs(5);

/// How long one fence of a close may wait, and what a refusal logs about it.
#[derive(Clone, Copy)]
struct CloseWait {
    fence: &'static str,
    /// When the close began to reserve its terminal.
    started: Instant,
    deadline: Instant,
}

impl CloseWait {
    fn refuse(self, terminal: crate::model::TerminalId, held: &'static str) -> ProtocolError {
        tracing::warn!(
            %terminal,
            fence = self.fence,
            elapsed = ?self.started.elapsed(),
            held,
            "refused to close a terminal at its deadline"
        );
        ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "Cagents is busy; retry closing this terminal",
            true,
        )
    }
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
    wait: CloseWait,
) -> Result<(Exclusive<'gate>, Result<Option<String>, String>), ProtocolError> {
    let registry = super::agent_execution::registry(host);
    let mut registry_locked = false;
    loop {
        let admission = gate
            .exclusive_when_free_until(wait.deadline)
            .ok_or_else(|| {
                let held = if gate.try_exclusive().is_none() {
                    "control gate"
                } else if registry_locked {
                    "registry"
                } else {
                    "nothing"
                };
                wait.refuse(terminal, held)
            })?;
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
        registry_locked = true;
        if Instant::now() >= wait.deadline {
            return Err(wait.refuse(terminal, "registry"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// An attached client is explicitly closing the worker it is using. A
/// request based on a saved pane or on an old result has to match the
/// ownership it saw, even for a pane with no shared view to validate.
enum CloseBasis<'a> {
    Attached,
    Saved(Option<&'a crate::workspace_model::views::CapturedTerminalSource>),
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
    basis: CloseBasis<'_>,
) -> Result<TerminalCloseRetirement, ProtocolError> {
    let capture = match basis {
        CloseBasis::Attached => None,
        CloseBasis::Saved(capture) => capture,
    };
    let gate = control_gate(host);
    let started = Instant::now();
    let deadline = started + CLOSE_FENCE_BUDGET;
    let wait = CloseWait {
        fence: "reserve",
        started,
        deadline,
    };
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
    let (mut reservation, previous) = {
        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if &current != captured {
            // A window can save this new terminal while the attached
            // client's Close drains earlier publications. Take that first
            // pin into the reservation, never a replacement or retry.
            let first_claim = matches!(basis, CloseBasis::Attached)
                && captured.is_none()
                && current.as_deref().is_some_and(super::model::initial_window_pin)
                && !expected.is_completed()
                && paired.is_none()
                && !state.removal_in_transition(terminal)
                && !state.terminal_retirements.contains_key(&terminal);
            if !first_claim {
                return Err(unavailable(
                    "Saved terminal ownership changed before close; no cleanup was started".into(),
                ));
            }
        }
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
            generation: Ok(current),
            ticket: entry.ticket,
            started,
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
        with_source_close_fence(host, &gate, terminal, wait, capture, reserve)
    } else {
        let (_admission, current) = close_fence(host, &gate, terminal, wait)?;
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
    wait: CloseWait,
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
        let held = if registry.is_some() {
            "control gate"
        } else {
            "registry"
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
        if Instant::now() >= wait.deadline {
            return Err(wait.refuse(terminal, held));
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
    let mut wait = CloseWait {
        fence: "finish",
        started: close.started,
        deadline: close.deadline.max(Instant::now() + CLOSE_FINISH_BUDGET),
    };
    let retirement =
        close
            .handle
            .completed_retirement_until(&close.source, &close.proof, wait.deadline);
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
    let (mut admission, current) = close_fence(host, &gate, close.terminal, wait)?;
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
        wait.fence = "finish after removing the pin";
        let (fenced, current) = close_fence(host, &gate, close.terminal, wait)?;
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
/// and again before it closes the original. The rest of
/// [`crate::chat::ACCOUNT_SWITCH_LIMIT`] is for its new process.
pub(super) const ACCOUNT_SWITCH_PATIENCE: Duration = Duration::from_secs(30);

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

/// Admits `request`, which holds `shared`, after asking the person where a
/// sandboxed session needs their go-ahead. What that session opens stays
/// admitted by the token this returns.
fn admit_shared_request_or_ask<'gate>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'gate ControlGate,
    shared: &mut Option<Shared<'gate>>,
    request: &ClientRequest,
    stream: Option<&UnixStream>,
) -> Result<Option<uuid::Uuid>, WireFailure> {
    use super::agent_execution::terminals::AdmissionOutcome;
    match admit_shared_request_or_challenge(host, client_id, request)? {
        AdmissionOutcome::Admitted => Ok(None),
        // The calling process was proved unconfined outside its provider's
        // sandbox (for example, after provider-side escalation). Mint a
        // single-connection approval token so a browser CDP endpoint
        // stays admitted across the 1-second recheck while the session lives.
        AdmissionOutcome::AdmittedOutsideSandbox => Ok(Some(uuid::Uuid::new_v4())),
        AdmissionOutcome::NeedsSandboxApproval(challenge) => {
            // Release control admission while waiting on the person so shutdown,
            // updates, and unrelated requests proceed unimpeded.
            drop(shared.take());
            await_sandbox_approval(host, client_id, stream, challenge)?;
            *shared = Some(if terminal_io_request(request) {
                gate.terminal_io()
            } else {
                gate.shared()
            });
            if stream.is_some_and(|stream| request_abandoned(stream, false)) {
                return Err(WireFailure::Abandoned);
            }
            admit_shared_request_after_sandbox_approval(host, client_id, request)?;
            Ok(Some(uuid::Uuid::new_v4()))
        }
    }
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
        Answer::HookReply { response, claim } => {
            super::agent_execution::mailbox::settle_hook_claim(
                host,
                claim,
                super::model::ClaimOutcome::KeepDelivered,
            );
            response
        }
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
    if let ClientRequest::ChatCommand { chat_id, command }
    | ClientRequest::ChatDeliver {
        chat_id, command, ..
    } = &request
        && (command.gives_work() || matches!(command, crate::chat::Command::SendQueuedNow))
    {
        // Before the gate, so that no other chat waits for one that starts.
        super::agent_execution::continuation::started(host, *chat_id);
    }
    let gate = control_gate(host);
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::RemoveMergedWorktree { .. },
    } = &request
    {
        return own_admission::keep_merged_worktree(host, client_id, &gate, &request);
    }
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::CloseTerminalProof(proof),
    } = &request
    {
        return own_admission::prove_terminal_close(
            host, client_id, &gate, &request, proof, stream,
        );
    }
    if let ClientRequest::ChatRecoverAccount {
        source,
        replacement,
        idle_generation: Some(generation),
        execution_environment,
    } = &request
    {
        return own_admission::switch_account(
            host,
            client_id,
            &gate,
            &request,
            source,
            replacement,
            *generation,
            execution_environment,
            stream,
        );
    }
    if let ClientRequest::DeviceOperation {
        operation: crate::device_service::Operation::AccountLifecycle { operation },
    } = &request
    {
        return own_admission::change_account(host, client_id, &gate, &request, operation);
    }
    use crate::device_service::Operation::{AccountsRead, AccountsRefresh};
    if let ClientRequest::DeviceOperation {
        operation: operation @ (AccountsRead | AccountsRefresh),
    } = &request
    {
        own_admission::ask_shell(host, client_id, &gate, &request, operation)?;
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
    let sandbox_approval =
        admit_shared_request_or_ask(host, client_id, &gate, &mut shared, &request, stream)?;
    if let ClientRequest::Agent {
        authority,
        operation: crate::agent_execution::Operation::Submit(submit),
    } = &request
        && let Some(spec) = submit.destination.launch()
    {
        return own_admission::start_agent(
            host,
            client_id,
            &gate,
            &mut shared,
            &request,
            authority,
            submit,
            spec,
            stream,
        );
    }
    if let ClientRequest::Agent {
        authority,
        operation:
            operation @ (crate::agent_execution::Operation::SendMessage(outgoing)
            | crate::agent_execution::Operation::Send(outgoing)
            | crate::agent_execution::Operation::Deliver(outgoing)),
    } = &request
        && let Some(reply) =
            super::agent_execution::mailbox::device_reply(host, authority, outgoing, None)
                .map_err(agent_acceptance_refusal)?
    {
        return own_admission::reply_to_device(host, &gate, shared, operation, reply, stream);
    }
    if let ClientRequest::Agent {
        authority,
        operation:
            operation @ (crate::agent_execution::Operation::Close(agent)
            | crate::agent_execution::Operation::CloseInterrupted { agent, .. }),
    } = &request
    {
        return own_admission::close_agent(
            host,
            client_id,
            &gate,
            &mut shared,
            &request,
            authority,
            operation,
            *agent,
            stream,
        );
    }
    if let ClientRequest::Command {
        authority,
        operation: crate::commands::Request::Run(run),
    } = &request
    {
        return own_admission::run_command(
            host, client_id, &gate, shared, &request, authority, run, stream,
        );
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
    if let ClientRequest::Agent {
        authority,
        operation: crate::agent_execution::Operation::Hook(hook),
    } = request
    {
        let answer = dispatch::agents::hook(host, client_id, authority, hook)?;
        return Ok((answer, Vec::new(), false));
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
    hello: Option<Trailer>,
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
        Some(hello) => postcard::experimental::serialized_size(&hello.with_frame(envelope)),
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
    peer_request: Option<super::device_trust::InFlightRequest>,
) {
    // Here too, until the client heard about a thread that didn't start.
    let in_hand = Arc::new(parting::hand_over());
    let answering = {
        let (host, delivery) = (Arc::clone(host), Arc::clone(delivery));
        let in_hand = Arc::clone(&in_hand);
        // A connection that closed meanwhile hears nothing. The outcome is
        // saved all the same, for whoever asks for the message next.
        move || {
            let _in_hand = in_hand;
            let _peer_request = peer_request;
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
    struct AbortOnPanic<'a> {
        delivery: &'a DeliveryQueue,
        armed: bool,
    }
    impl Drop for AbortOnPanic<'_> {
        fn drop(&mut self) {
            if self.armed {
                self.delivery
                    .abort("the client writer stopped unexpectedly");
            }
        }
    }
    let mut panic_guard = AbortOnPanic {
        delivery: &delivery,
        armed: true,
    };
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    while let Some(message) = delivery.pop() {
        let result = message.write(&mut codec, &mut stream).and_then(|()| {
            stream
                .flush()
                .map_err(|error| format!("the client reply could not be flushed: {error}"))
        });
        let ok = result.is_ok();
        message.notify_flushed(ok);
        if let Err(error) = result {
            // Queued frames cannot be delivered, so there is nothing to drain
            // and the peer only sees the EOF below; `abort` records why.
            delivery.abort(error);
            break;
        }
    }
    panic_guard.armed = false;
    delivery.finish_writing();
    // Shut down writing before reading: on Darwin, SHUT_RDWR returns ENOTCONN
    // before shutting down the write half if the peer already closed its write
    // side (SS_CANTRCVMORE).
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.shutdown(Shutdown::Read);
}

#[cfg(test)]
pub(in crate::host) mod tests;
