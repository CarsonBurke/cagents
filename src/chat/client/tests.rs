use super::fixture::{host_proof, restore_with_lineage};
use super::*;

fn read_existing_only_request(server: &mut UnixStream) -> ClientEnvelope {
    use ipc::named::{Frame, ResolveExistingChat};

    match FrameCodec::new(ipc::MAX_FRAME_BYTES)
        .read_decoding(server, Frame::<ClientEnvelope>::decode)
        .unwrap()
        .unwrap()
    {
        Frame::Baseline(request) => {
            assert!(
                !matches!(request.request, ClientRequest::ResolveUpgradeChat { .. }),
                "existing-only restore must not request a restart-capable lookup"
            );
            request
        }
        Frame::Named(request) => {
            assert_eq!(request.capability(), Some(ResolveExistingChat::CAPABILITY));
            let ResolveExistingChat { source } = request.decode_payload().unwrap();
            ClientEnvelope {
                version: request.version,
                request_id: request.request_id,
                proof: Some(request.proof),
                request: ClientRequest::ResolveUpgradeChat { source },
            }
        }
    }
}

fn write_recovery_reply(
    server: &mut UnixStream,
    request: &ClientEnvelope,
    proof: &HostSessionProof,
    message: ServerMessage,
    existing_only: bool,
) {
    use ipc::capabilities::Capabilities;
    use ipc::named::{NamedEnvelope, ResolveExistingChat};

    let capability = ResolveExistingChat::CAPABILITY;
    let request_id = request.request_id;
    let reply = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request_id),
        proof: proof.clone(),
        message,
    };
    match &reply.message {
        ServerMessage::Response {
            response: ServerResponse::Connected { .. },
        } if existing_only => {
            ipc::write_frame(server, &Capabilities::only(capability).with_frame(reply)).unwrap();
        }
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved { session },
        } if existing_only => {
            assert_eq!(request.proof.as_ref(), Some(proof));
            let frame = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request_id,
                proof.clone(),
                capability,
                session,
            )
            .unwrap();
            ipc::write_frame(server, &frame.wire()).unwrap();
        }
        _ => ipc::write_frame(server, &reply).unwrap(),
    }
}

#[test]
fn chat_read_timeout_reset_preserves_a_closed_peers_buffered_data() {
    use std::io::{Read as _, Write as _};
    let (mut client, mut peer) = UnixStream::pair().unwrap();
    set_chat_timeouts(&client).unwrap();
    peer.write_all(b"last frame").unwrap();
    drop(peer);

    crate::descriptor::set_read_timeout_or_hangup(&client, None).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"last frame");
}

#[test]
fn active_model_sidechannel_survives_snapshots_patches_and_hidden_publications() {
    let publications = Publications::new(Snapshot {
        generation: 4,
        ..Snapshot::default()
    });
    let body = AtomicBool::new(true);
    let model = super::super::ActiveModel {
        id: "actual".into(),
        label: "Actual model".into(),
        reasoning: Some("high".into()),
        default_reasoning: Some("medium".into()),
        aliases: Vec::new(),
    };
    assert!(publications.active_model(2, Some(model.clone()), &body));
    assert!(
        !publications.active_model(1, None, &body),
        "late attach status cannot rewind a live update"
    );
    assert_eq!(
        publications.replace(
            Snapshot {
                generation: 5,
                ..Snapshot::default()
            },
            &body,
            false,
            false
        ),
        Some(true)
    );
    let base = publications.current.load_full();
    assert_eq!(base.snapshot.active_model.as_ref(), Some(&model));
    assert_eq!(base.snapshot.active_model_revision, 2);
    let patch = Publication::next(
        &base,
        Snapshot {
            generation: 6,
            ..Snapshot::default()
        },
        true,
        append::Lineage::default(),
    );
    assert_eq!(patch.snapshot.active_model.as_ref(), Some(&model));
    body.store(false, Ordering::Release);
    assert!(publications.active_model(3, None, &body));
    assert!(!publications.current.load().resident);
    assert!(publications.current.load().snapshot.active_model.is_none());
    assert!(publications.active_model(4, Some(model.clone()), &body));
    assert_eq!(
        publications.current.load().snapshot.active_model.as_ref(),
        Some(&model)
    );
    assert_eq!(
        publications.replace(
            Snapshot {
                generation: 7,
                ..Snapshot::default()
            },
            &body,
            false,
            false
        ),
        Some(false)
    );
    assert_eq!(
        publications.current.load().snapshot.active_model.as_ref(),
        Some(&model)
    );
}

/// The daemon tells a surface every address it knows, as it learns one
/// and once on attaching, in whichever order those arrive.
#[test]
fn agent_addresses_accumulate_in_any_order_they_arrive() {
    let address = |address: &str, subagent: &str| super::super::AgentAddress {
        address: address.into(),
        subagent: subagent.into(),
    };
    let mut known = AgentAddresses::default();
    let shared = known.clone();
    assert!(learn_addresses(
        &mut known,
        vec![
            address("a1892b93e88999a7d", "toolu_relocate"),
            address("a77f00d1e2b3c4d5a", "toolu_review"),
        ]
    ));
    // The copy a frame holds is not changed under it.
    assert!(shared.is_empty());
    let learned = known.clone();
    // An older list, sent on attaching after a newer one, adds nothing,
    // and an address keeps the agent it first named.
    assert!(!learn_addresses(
        &mut known,
        vec![address("a1892b93e88999a7d", "toolu_other")]
    ));
    assert!(Arc::ptr_eq(&known, &learned), "nothing new is not a change");
    assert_eq!(known["a1892b93e88999a7d"], "toolu_relocate");
    assert_eq!(known.len(), 2);
}

static REPLACEMENT_GATES: Mutex<
    BTreeMap<usize, (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
> = Mutex::new(BTreeMap::new());

pub(super) fn pause_before_replacement(owner: usize) {
    let gate = REPLACEMENT_GATES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&owner);
    if let Some((paused, resume)) = gate {
        paused.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
    }
}

static PUBLICATION_GATES: Mutex<
    BTreeMap<TerminalId, (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
> = Mutex::new(BTreeMap::new());
pub(super) fn pause_before_publication(chat: TerminalId) {
    let gate = PUBLICATION_GATES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&chat);
    if let Some((paused, resume)) = gate {
        paused.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
    }
}

thread_local! {
    static REPLY_ADMISSION_GATE: std::cell::Cell<Option<(
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    )>> = const { std::cell::Cell::new(None) };
}

pub(super) fn pause_before_reply_admission() {
    if let Some((paused, resume)) = REPLY_ADMISSION_GATE.with(|gate| gate.take()) {
        paused.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(10)).unwrap();
    }
}

#[test]
fn admission_capacity_is_typed_and_keeps_daemon_detail() {
    for (code, recovery) in [
        (
            ipc::ProtocolErrorCode::ChatCapacity,
            super::super::Recovery::Capacity,
        ),
        (
            ipc::ProtocolErrorCode::AccountRemoved,
            super::super::Recovery::Account(None),
        ),
        (
            ipc::ProtocolErrorCode::TerminalUnavailable,
            super::super::Recovery::Retry,
        ),
    ] {
        let failure = start_failure(ipc::ProtocolError::new(
            code,
            "128 resident; limit 128",
            true,
        ));
        assert_eq!(failure.recovery, recovery);
        assert_eq!(failure.message, "128 resident; limit 128");
    }
    // Text alone must never turn a provider failure into capacity recovery.
    assert_eq!(
        start_failure(ipc::ProtocolError::new(
            ipc::ProtocolErrorCode::TerminalUnavailable,
            "Daemon native chat capacity reached",
            true,
        ))
        .recovery,
        super::super::Recovery::Retry,
    );
}

#[test]
fn chat_start_preserves_managed_account_eligibility_at_protocol_boundary() {
    use super::super::Recovery;
    use ipc::{ProtocolError, ProtocolErrorCode, RemovedAccount};

    const MANAGED_ACCOUNT_REMOVED_PROTOCOL: u16 = 266;

    let proof = host_proof("account-refusal");
    for restorable_home in [false, true] {
        let removed = RemovedAccount {
            provider: crate::agent::Provider::Codex,
            key: uuid::Uuid::new_v4(),
            restorable_home,
        };
        let refusal = ProtocolError::new(
            ProtocolErrorCode::ManagedAccountRemoved(removed),
            "The daemon's diagnostic",
            false,
        );
        let (mut client, mut daemon) = UnixStream::pair().unwrap();
        for (version, expected_account) in [
            (ipc::CANDIDATE_LINE_PROTOCOL, None),
            (MANAGED_ACCOUNT_REMOVED_PROTOCOL - 1, None),
            (MANAGED_ACCOUNT_REMOVED_PROTOCOL, Some(removed)),
            (PROTOCOL_VERSION, Some(removed)),
        ] {
            ipc::write_frame(
                &mut daemon,
                &ServerEnvelope {
                    version,
                    request_id: Some(1),
                    proof: proof.clone(),
                    message: ServerMessage::Error(refusal.clone()),
                },
            )
            .unwrap();
            let failure = if version == PROTOCOL_VERSION {
                let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
                receive_start(&mut client, &mut codec, 1, Some(&proof)).unwrap_err()
            } else {
                // receive_start requires the matching protocol of this binary.
                let envelope: ServerEnvelope = ipc::read_frame(&mut client).unwrap().unwrap();
                let ServerMessage::Error(error) = envelope.message else {
                    panic!("expected a refusal at protocol {version}");
                };
                assert_eq!(
                    error.code,
                    expected_account.map_or(
                        ProtocolErrorCode::AccountRemoved,
                        ProtocolErrorCode::ManagedAccountRemoved,
                    ),
                    "protocol {version}, restorable_home={restorable_home}"
                );
                assert!(!error.retryable, "protocol {version}");
                start_failure(error)
            };
            assert_eq!(
                failure.recovery,
                Recovery::Account(expected_account),
                "protocol {version}, restorable_home={restorable_home}"
            );
            assert_eq!(failure.message, refusal.message, "protocol {version}");
        }
    }
}

#[test]
fn start_recovery_uses_retryability_without_losing_typed_recovery() {
    use super::super::Recovery;
    use ipc::ProtocolErrorCode;

    for retryable in [false, true] {
        for (code, recovery) in [
            (ProtocolErrorCode::AccountRemoved, Recovery::Account(None)),
            (ProtocolErrorCode::ChatCapacity, Recovery::Capacity),
            (
                ProtocolErrorCode::InvalidRequest,
                if retryable {
                    Recovery::Retry
                } else {
                    Recovery::Blocked
                },
            ),
            (
                ProtocolErrorCode::TerminalUnavailable,
                if retryable {
                    Recovery::Retry
                } else {
                    Recovery::Blocked
                },
            ),
            (
                ProtocolErrorCode::Internal,
                if retryable {
                    Recovery::Retry
                } else {
                    Recovery::Blocked
                },
            ),
        ] {
            let failure = start_failure(ipc::ProtocolError::new(
                code,
                "the daemon's exact reason",
                retryable,
            ));
            assert_eq!(
                failure.recovery, recovery,
                "{code:?}, retryable={retryable}"
            );
            assert_eq!(failure.message, "the daemon's exact reason");
        }
    }
}

/// The daemon's busy refusal of an exclusive start, such as an account
/// switch, is typed apart from other retryable failures, because it alone
/// proves nothing was admitted. Only its own whole retryable sentence.
#[test]
fn only_the_daemons_busy_refusal_is_typed_busy() {
    use super::super::Recovery;
    use ipc::ProtocolErrorCode;

    let recovery = |message: &str, retryable| {
        start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::Internal,
            message,
            retryable,
        ))
        .recovery
    };
    let busy = start_failure(ipc::ProtocolError::daemon_busy());
    assert_eq!(busy.recovery, Recovery::Busy);
    assert_eq!(busy.message, ipc::DAEMON_BUSY);
    assert!(!Recovery::Busy.is_blocked());
    assert_eq!(recovery(ipc::DAEMON_BUSY, false), Recovery::Blocked);
    assert_eq!(
        recovery(&format!("Provider said: {}", ipc::DAEMON_BUSY), true),
        Recovery::Retry
    );
}

/// A window asks again by itself only for the refusals that say the daemon is
/// still bringing the chat up or taking it over.
#[test]
fn only_a_chat_coming_up_is_worth_asking_for_again_unasked() {
    use super::super::OWNERSHIP_CHANGING;
    use ipc::ProtocolErrorCode;

    let refused = |message: &str, retryable| {
        start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            message,
            retryable,
        ))
        .is_ownership_changing()
    };
    assert!(refused(OWNERSHIP_CHANGING, true));
    assert!(refused(ipc::DAEMON_TAKING_OVER, true));
    assert!(!refused(OWNERSHIP_CHANGING, false));
    assert!(!refused("Exact native chat not found", true));
}

/// A request the daemon's startup recovery does not admit is refused with
/// the daemon's own sentence, as `host::client` words it, and only that
/// unavailable, non-retryable refusal reads as waiting on update recovery.
#[test]
fn only_the_startup_recovery_refusal_waits_on_update_recovery() {
    use super::super::{Recovery, STARTUP_RECOVERY_REFUSAL};
    use ipc::ProtocolErrorCode;

    let held = format!(
        "{STARTUP_RECOVERY_REFUSAL}; inspect available sessions or explicitly Close the original actor: Codex server did not open its local socket within 15 seconds"
    );
    let failure = start_failure(ipc::ProtocolError::new(
        ProtocolErrorCode::StartupRecoveryHeld,
        held.clone(),
        false,
    ));
    assert_eq!(failure.recovery, Recovery::UpdateRecovery);
    assert_eq!(
        failure.message, held,
        "the daemon's reason stays the details"
    );
    assert!(Recovery::UpdateRecovery.is_blocked());
    // Another code, or a sentence that only quotes it, is an ordinary refusal.
    for (code, message) in [
        (ProtocolErrorCode::Internal, held.clone()),
        (
            ProtocolErrorCode::TerminalUnavailable,
            format!("Provider said: {held}"),
        ),
    ] {
        assert_eq!(
            start_failure(ipc::ProtocolError::new(code, message, false)).recovery,
            Recovery::Blocked
        );
    }
}

/// The daemon refuses a conversation whose restart after an update failed
/// and was stopped with a retryable unavailable error, but repeating the
/// same restore only meets it again. Only the daemon's own sentence reads
/// as stopped by the update; a message that quotes it stays a retry.
#[test]
fn only_the_stopped_restart_refusal_reads_as_stopped_by_the_update() {
    use super::super::{Recovery, update_restart_stopped};
    use ipc::ProtocolErrorCode;

    let stopped = update_restart_stopped("Codex server exited before opening its local socket");
    assert_eq!(
        update_restart_stopped(
            "Provider exited with exit status: 1\nCodex server exited before opening its local socket"
        ),
        stopped.replace("local socket.", "local socket (exit status: 1).")
    );
    let failure = start_failure(ipc::ProtocolError::new(
        ProtocolErrorCode::UpdateRestartStopped,
        stopped.clone(),
        true,
    ));
    assert_eq!(failure.recovery, Recovery::UpdateStopped);
    assert_eq!(
        failure.message, stopped,
        "the daemon's reason stays the details"
    );
    assert!(Recovery::UpdateStopped.is_blocked());
    assert_eq!(
        start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            format!("Provider said: {stopped}"),
            true,
        ))
        .recovery,
        Recovery::Retry
    );
}

/// A recovery pane whose conversation the update stopped reports that, with
/// the daemon's words, rather than a retry of the attachment it just made,
/// and asks the daemon for nothing more.
#[test]
fn recovery_restore_reports_a_conversation_the_update_stopped() {
    let stopped = super::super::update_restart_stopped(
        "Codex server did not open its local socket within 15 seconds",
    );
    let (stream, mut server) = UnixStream::pair().unwrap();
    let live = host_proof("recovery");
    let mut saved = omp_card(Some(CONVERSATION), Some(host_proof("old")));
    saved.launch.provider = crate::agent::Provider::Codex;
    saved.launch.recipe.program = "codex".into();
    let expected = saved.clone();
    let refusal = stopped.clone();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for step in 0..2 {
            let envelope = read_existing_only_request(&mut server);
            let message = match (step, envelope.request.clone()) {
                (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: live.clone(),
                        resumed: vec![],
                    },
                },
                (1, ClientRequest::ResolveUpgradeChat { source }) if source == expected => {
                    ServerMessage::Error(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::UpdateRestartStopped,
                        refusal.clone(),
                        true,
                    ))
                }
                other => panic!("recovery must not prepare or start a provider: {other:?}"),
            };
            write_recovery_reply(&mut server, &envelope, &live, message, true);
        }
        let extra: Option<ClientEnvelope> = ipc::read_frame(&mut server).unwrap();
        assert!(
            extra.is_none(),
            "a stopped conversation sent an extra request"
        );
    });
    let failure = ClientHandle::connect_on(
        crate::device::registry().primary(),
        stream,
        saved,
        Intent::RestoreExisting,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .err()
    .expect("the stopped conversation must refuse");
    assert_eq!(failure.recovery, super::super::Recovery::UpdateStopped);
    assert_eq!(failure.message, stopped);
    worker.join().unwrap();
}

/// A daemon too busy to finish a switch's handshake refuses it as busy;
/// one that can't be reached at all does not claim to be busy, and an
/// update in progress is.
#[test]
fn a_switch_whose_handshake_timed_out_is_unanswered_not_busy() {
    use super::super::Recovery;
    use crate::terminal::HostedTerminalStartError;

    let timed_out = switch_unadmitted(HostedTerminalStartError::HostProtocol(
        crate::control::ControlError::ReplyTimeout {
            timeout: Duration::from_secs(30),
            error: ipc::FrameError::Io(io::ErrorKind::WouldBlock.into()),
        },
    ));
    // Nothing says another operation holds the daemon; it may be hung.
    assert_eq!(timed_out.recovery, Recovery::Unresponsive);
    assert!(!Recovery::Unresponsive.is_blocked());
    assert!(timed_out.message.contains("did not answer within 30 s"));
    // A selected device's daemon, first reached by the connection handed to
    // the switch, fails its handshake as the switch's own handshake did.
    let device_timed_out = switch_unadmitted(HostedTerminalStartError::Connect(
        crate::control::ControlError::ReplyTimeout {
            timeout: Duration::from_secs(30),
            error: ipc::FrameError::Io(io::ErrorKind::WouldBlock.into()),
        },
    ));
    assert_eq!(device_timed_out.recovery, Recovery::Unresponsive);
    assert!(
        device_timed_out
            .message
            .contains("did not answer within 30 s")
    );
    let refused = |code, message: &str, retryable| {
        switch_unadmitted(HostedTerminalStartError::Connect(
            crate::control::ControlError::Remote {
                code,
                message: message.into(),
                retryable,
            },
        ))
    };
    let busy = refused(ipc::ProtocolErrorCode::DaemonBusy, ipc::DAEMON_BUSY, true);
    assert_eq!(busy.recovery, Recovery::Busy);
    assert_eq!(busy.message, ipc::DAEMON_BUSY);
    assert_eq!(
        refused(
            ipc::ProtocolErrorCode::Internal,
            "refused before any effect",
            false
        )
        .recovery,
        Recovery::NotAdmitted
    );
    for unreachable in [
        HostedTerminalStartError::HostProtocol(crate::control::ControlError::ConnectionClosed),
        HostedTerminalStartError::Connect(crate::control::ControlError::ConnectionClosed),
        HostedTerminalStartError::HostSocket {
            path: "/run/cagents.sock".into(),
            source: io::ErrorKind::ConnectionRefused.into(),
        },
        HostedTerminalStartError::SocketPath(io::ErrorKind::NotFound.into()),
        HostedTerminalStartError::HostIncompatible { actual: 1 },
    ] {
        // Nothing was asked of a daemon, so nothing marks the account
        // removed.
        assert_eq!(switch_unadmitted(unreachable).recovery, Recovery::Unreached);
    }
    assert!(!Recovery::Unreached.is_blocked());
    assert_eq!(
        switch_unadmitted(HostedTerminalStartError::UpdateInProgress(
            crate::instance::UpdateInProgress
        ))
        .recovery,
        Recovery::Busy
    );
}

/// A refusal the daemon marks as coming before any effect is typed as
/// such whatever its sentence or retryability, and keeps the sentence.
/// The daemon's busy refusal stays busy.
#[test]
fn a_refusal_before_any_effect_is_typed_not_admitted_with_its_reason() {
    use super::super::Recovery;
    use ipc::ProtocolErrorCode;

    for retryable in [false, true] {
        let failure = start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            "This conversation has an explicitly pinned account",
            retryable,
        ));
        assert_eq!(failure.recovery, Recovery::NotAdmitted, "{retryable}");
        assert_eq!(
            failure.message,
            "This conversation has an explicitly pinned account"
        );
    }
    assert!(!Recovery::NotAdmitted.is_blocked());
    // The same sentence under the code an older daemon sent proves
    // nothing about what changed.
    assert_eq!(
        start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "This conversation has an explicitly pinned account",
            false,
        ))
        .recovery,
        Recovery::Blocked
    );
    assert_eq!(
        start_failure(ipc::ProtocolError::new(
            ProtocolErrorCode::NotAdmitted,
            ipc::DAEMON_BUSY,
            true,
        ))
        .recovery,
        Recovery::NotAdmitted
    );
}

/// A switch's connection that fails before its request is written asked
/// the daemon nothing, so no outcome of it reads as a removed account or
/// a plain retry: a timed out handshake is unanswered, a dropped or
/// mismatched one unreached, a busy refusal busy, and any other refusal
/// of the handshake keeps its reason.
#[test]
fn a_switch_that_failed_before_its_request_asked_nothing() {
    use super::super::Recovery;
    use ipc::{ProtocolError, ProtocolErrorCode};

    let unanswered = switch_unasked(HandshakeError::Unanswered(
        "the background service did not answer within 70 s".into(),
    ));
    assert_eq!(unanswered.recovery, Recovery::Unresponsive);
    assert_eq!(
        unanswered.message,
        "the background service did not answer within 70 s"
    );
    for unreached in [
        HandshakeError::Transport("Daemon disconnected".into()),
        HandshakeError::Transport(
            "Daemon version mismatch; use matched cagents executables".into(),
        ),
        HandshakeError::ProofChanged(None),
        HandshakeError::Protocol(ProtocolError::new(
            ProtocolErrorCode::UnsupportedVersion,
            "unsupported protocol",
            false,
        )),
    ] {
        assert_eq!(switch_unasked(unreached).recovery, Recovery::Unreached);
    }
    assert_eq!(
        switch_unasked(HandshakeError::Protocol(ProtocolError::daemon_busy())).recovery,
        Recovery::Busy
    );
    for code in [
        ProtocolErrorCode::InvalidRequest,
        ProtocolErrorCode::TerminalUnavailable,
        // The handshake names no account, so this is not the source's.
        ProtocolErrorCode::AccountRemoved,
    ] {
        let refused = switch_unasked(HandshakeError::Protocol(ProtocolError::new(
            code,
            "the daemon's exact reason",
            true,
        )));
        assert_eq!(refused.recovery, Recovery::NotAdmitted, "{code:?}");
        assert_eq!(refused.message, "the daemon's exact reason");
    }
    // Any other start keeps the existing classification of the same
    // failures.
    assert_eq!(
        connect_failure(
            HandshakeError::Unanswered("the background service did not answer within 70 s".into()),
            false
        )
        .recovery,
        Recovery::Retry
    );
    assert_eq!(
        connect_failure(HandshakeError::ProofChanged(None), true).recovery,
        Recovery::Blocked
    );
}

/// A switch's handshake that the daemon leaves unanswered past its read
/// timeout is unresponsive, and one whose connection closes first is
/// unreached.
#[test]
fn a_switch_handshake_that_times_out_or_closes_is_typed_by_how_it_ended() {
    use super::super::Recovery;

    for (closes, expected) in [(false, Recovery::Unresponsive), (true, Recovery::Unreached)] {
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        if closes {
            drop(server);
        }
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let failure =
            receive_handshake(&mut client, &mut codec, 1, None, Duration::from_millis(50))
                .map_err(switch_unasked)
                .unwrap_err();
        assert_eq!(failure.recovery, expected, "{failure:?}");
    }
}

/// Attaches `session` with `intent` over a connection to a daemon fixture
/// that reads the chat's `Connect` and then either refuses it with
/// `refusal` or closes, as a bridge does that reached nothing.
fn attach_to_a_daemon_that(intent: Intent, refusal: Option<ipc::ProtocolError>) -> StartFailure {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let daemon = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello: ClientEnvelope = ipc::read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
        let Some(refusal) = refusal else {
            return;
        };
        ipc::write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: host_proof("refusing"),
                message: ServerMessage::Error(refusal),
            },
        )
        .unwrap();
        let extra: Option<ClientEnvelope> = ipc::read_frame(&mut peer).unwrap();
        assert!(extra.is_none(), "a refused handshake asked for more");
    });
    let failure = ClientHandle::connect_on(
        crate::device::registry().primary(),
        stream,
        stranded_claude(Some(CONVERSATION)),
        intent,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .err()
    .expect("nothing can be attached");
    daemon.join().unwrap();
    failure
}

/// An attach-only restore, which is how a window that may start nothing
/// rejoins a conversation, tells an outage from the conversation's own
/// answer: a connection that reached no daemon is waited out, a daemon
/// that took it but never answered is unresponsive, and a daemon that
/// answered keeps its own reason. A start that may start the daemon reads
/// the same closed connection as a plain retry.
#[test]
fn an_attach_only_restore_tells_an_unreached_daemon_from_one_that_answered() {
    use super::super::Recovery;
    use ipc::{ProtocolError, ProtocolErrorCode};

    let closed = attach_to_a_daemon_that(Intent::RestoreExisting, None);
    assert_eq!(closed.recovery, Recovery::Unreached, "{closed:?}");
    assert_eq!(
        attach_to_a_daemon_that(Intent::Restore, None).recovery,
        Recovery::Retry
    );

    let refused = attach_to_a_daemon_that(
        Intent::RestoreExisting,
        Some(ProtocolError::new(
            ProtocolErrorCode::TerminalUnavailable,
            "the daemon's exact reason",
            false,
        )),
    );
    assert_eq!(refused.recovery, Recovery::Blocked, "{refused:?}");
    assert_eq!(refused.message, "the daemon's exact reason");

    // A daemon that took the connection but left its handshake unanswered.
    let (mut client, _server) = UnixStream::pair().unwrap();
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let unanswered = receive_handshake(&mut client, &mut codec, 1, None, Duration::from_millis(50))
        .map_err(|error| attach_unasked(crate::device::registry().primary(), error, false))
        .unwrap_err();
    assert_eq!(
        unanswered.recovery,
        Recovery::Unresponsive,
        "{unanswered:?}"
    );
    // A different daemon than the one the restore named answered: no
    // outage either.
    assert_eq!(
        attach_unasked(
            crate::device::registry().primary(),
            HandshakeError::ProofChanged(None),
            true
        )
        .recovery,
        Recovery::Blocked
    );
    assert_eq!(
        attach_unasked(
            crate::device::registry().primary(),
            HandshakeError::ProofChanged(None),
            false
        )
        .recovery,
        Recovery::Retry
    );
}

/// A device window's automatic rejoin goes over the device's no-start
/// bridge and never the one that starts its daemon. What the bridge found
/// decides what the pane does next: a device SSH can't reach is waited
/// for, and a device that's back without its daemon is no outage, since
/// only starting the daemon, the reader's Reconnect, brings the chat back;
/// a terminal's rejoin gets the same connection failure and the same
/// account of the device. The reader's Reconnect then goes over the bridge
/// that starts it.
///
/// The fixture device's cagents predates multiplexing, so its streams take
/// the per-connection bridge; `device::multiplex` tests that a multiplexed
/// session reports a missing daemon the same way. It runs in a process of
/// its own: a process selects its device once.
#[test]
fn a_device_windows_rejoin_uses_only_the_no_start_bridge_and_says_what_it_found() {
    use super::super::Recovery;
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "CAGENTS_TEST_DEVICE_WINDOW_REJOIN";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = std::path::PathBuf::from(root);
        let (mode, log) = (root.join("mode"), root.join("ssh.log"));
        // This computer, with no daemon running: the attempt reaches
        // nothing and starts nothing.
        let local = chat_stream(crate::device::registry().primary(), Intent::RestoreExisting)
            .err()
            .expect("no daemon runs");
        assert_eq!(local.recovery, Recovery::Unreached, "{local:?}");
        let socket = crate::terminal::existing_daemon_socket_path().unwrap();
        assert!(!socket.exists(), "a rejoin started a daemon");

        crate::device::save(crate::device::Device {
            name: "fixture".into(),
            host: "fixture".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("fixture")).unwrap();
        let _cleanup = crate::device::Cleanup;
        let rejoin = |intent| {
            ClientHandle::connect(
                crate::device::registry().primary(),
                stranded_claude(Some(CONVERSATION)),
                intent,
                None,
                false,
                |_| {},
            )
            .err()
            .expect("the fixture device hosts nothing")
        };
        // What a terminal's rejoin sees: a connection that reached nothing.
        let terminal_rejoin_fails = || {
            use crate::control::ControlError;
            let socket = crate::terminal::existing_daemon_socket_path().unwrap();
            matches!(
                crate::control::ControlClient::connect(&socket).err(),
                Some(
                    ControlError::ConnectionClosed
                        | ControlError::Frame(ipc::FrameError::Io(_))
                        | ControlError::Connect(_)
                )
            )
        };

        std::fs::write(&mode, "unreachable").unwrap();
        let away = rejoin(Intent::RestoreExisting);
        assert_eq!(away.recovery, Recovery::Unreached, "{away:?}");
        assert!(terminal_rejoin_fails());
        assert!(!crate::device::existing_daemon_missing());

        std::fs::write(&mode, "absent").unwrap();
        // A recent connection refusal holds automatic rejoins back. Until
        // SSH actually runs again, only the earlier outage is known. Check
        // the very first new dial so a lost absence report fails the test.
        let previous = std::fs::metadata(&log).unwrap().len();
        let stopped = loop {
            let attempt = rejoin(Intent::RestoreExisting);
            if std::fs::metadata(&log).unwrap().len() != previous {
                break attempt;
            }
            assert_eq!(attempt.recovery, Recovery::Unreached, "{attempt:?}");
            thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(stopped.recovery, Recovery::DaemonStopped, "{stopped:?}");
        assert!(
            stopped.message.contains("nothing was started"),
            "{stopped:?}"
        );
        assert!(terminal_rejoin_fails());
        assert!(crate::device::existing_daemon_missing());

        let bridges = |log: &str| {
            log.lines()
                .filter(|line| line.contains("daemon bridge"))
                .map(|line| line.contains("--no-start"))
                .collect::<Vec<_>>()
        };
        let attempted = bridges(&std::fs::read_to_string(&log).unwrap());
        assert!(!attempted.is_empty(), "the device was asked");
        assert!(
            attempted.iter().all(|no_start| *no_start),
            "a rejoin ran a bridge that starts the daemon"
        );

        // The reader's Reconnect after the rejoin gave up.
        let reconnect = rejoin(Intent::Restore);
        assert_ne!(reconnect.recovery, Recovery::DaemonStopped, "{reconnect:?}");
        let attempted = bridges(&std::fs::read_to_string(&log).unwrap());
        assert!(
            attempted.iter().any(|no_start| !no_start),
            "Reconnect did not go over the bridge that starts the daemon"
        );
        return;
    }

    // Short, so the bridges' socket paths fit whatever TMPDIR says.
    let directory = tempfile::Builder::new()
        .prefix("rj-")
        .tempdir_in("/var/tmp")
        .unwrap();
    let root = &directory.path().canonicalize().unwrap();
    for leaf in ["bin", "home", "runtime", "config", "data", "cache"] {
        std::fs::create_dir(root.as_path().join(leaf)).unwrap();
    }
    std::fs::set_permissions(
        root.as_path().join("runtime"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    // The device's SSH: it logs each command, and either never reaches the
    // device or reaches one whose cagents predates multiplexing and has no
    // daemon running, which its no-start bridge reports as such.
    let ssh = root.as_path().join("bin/ssh");
    std::fs::write(
        &ssh,
        format!(
            r#"#!/bin/sh
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
printf '%s\n' "$*" >> '{log}'
case " $* " in *" -O "*) exit 0;; esac
if [ "$(cat '{mode}')" = unreachable ]; then
  echo 'ssh: connect to host fixture port 22: Connection refused' >&2
  exit 255
fi
case "$*" in
  *--multiplex*) echo "error: unexpected argument '--multiplex' found" >&2; exit 2;;
  *--no-start*) printf 'cagents daemon bridge: started\ncagents daemon bridge: daemon_not_running\n' >&2; exit 69;;
  *) echo 'cagents daemon bridge: started' >&2; exit 1;;
esac
"#,
            log = root.as_path().join("ssh.log").display(),
            mode = root.as_path().join("mode").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let name = thread::current().name().unwrap().to_owned();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.as_path().join("bin").display()),
        )
        .env("HOME", root.as_path().join("home"))
        .env("XDG_RUNTIME_DIR", root.as_path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.as_path().join("config"))
        .env("XDG_DATA_HOME", root.as_path().join("data"))
        .env("XDG_CACHE_HOME", root.as_path().join("cache"))
        .env(CHILD, root.as_path());
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // A bridge or handshake that never ends fails the test, not the run.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A daemon fixture for one automatic account switch on `peer`: it answers
/// the handshake once `proceed` says so, then hands each later frame (or
/// the end of the client's writing) to `then`.
fn switch_daemon(
    mut peer: UnixStream,
    proceed: std::sync::mpsc::Receiver<()>,
    then: impl FnOnce(&mut UnixStream, &HostSessionProof) + Send + 'static,
) -> JoinHandle<()> {
    use ipc::{read_frame, write_frame};
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    thread::spawn(move || {
        let proof = host_proof("switch");
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        proceed.recv().unwrap();
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            },
        )
        .unwrap();
        then(&mut peer, &proof);
    })
}

/// Starts an automatic switch of a conversation to another account on
/// `stream`, on a thread of its own as the window does.
fn switch_on(
    stream: UnixStream,
    cancel: SwitchCancel,
) -> JoinHandle<Result<ClientHandle, StartFailure>> {
    let source = omp_card(Some(CONVERSATION), Some(host_proof("switch")));
    let mut replacement = source.clone();
    replacement.id = TerminalId::new();
    replacement.proof = None;
    thread::spawn(move || {
        ClientHandle::connect_on(
            crate::device::registry().primary(),
            stream,
            replacement,
            Intent::Start,
            None,
            false,
            Some(AccountMove {
                source,
                automatic: Some((7, cancel)),
                asked: &Cell::new(None),
            }),
            None,
            |_| {},
        )
    })
}

/// A send cancelled while its switch was still connecting never asks the
/// daemon for the switch, however late the connection is made.
#[test]
fn a_switch_cancelled_while_connecting_asks_the_daemon_nothing() {
    let (stream, peer) = UnixStream::pair().unwrap();
    let (proceed, connected) = std::sync::mpsc::channel();
    let cancel = SwitchCancel::default();
    let daemon = switch_daemon(peer, connected, |peer, _| {
        assert!(
            ipc::read_frame::<ClientEnvelope>(peer).unwrap().is_none(),
            "a cancelled switch writes no request"
        );
    });
    let switch = switch_on(stream, cancel.clone());
    assert_eq!(cancel.cancel(), Cancelled::BeforeAsking);
    proceed.send(()).unwrap();
    let failure = switch.join().unwrap().err().expect("nothing was switched");
    assert_eq!(failure.recovery, super::super::Recovery::NotAdmitted);
    daemon.join().unwrap();
}

/// A send cancelled once the daemon has the switch request closes only the
/// connection's write side, which is how the daemon learns to withdraw a
/// switch still waiting for admission, and still reads the daemon's answer.
/// Once that answer is in, cancelling leaves the connection alone.
#[test]
fn a_switch_cancelled_while_waiting_is_withdrawn_through_its_write_side() {
    use ipc::{ProtocolError, ProtocolErrorCode, read_frame, write_frame};
    const WITHDRAWN: &str = "The client withdrew the request while it was waiting for the daemon";
    let (stream, peer) = UnixStream::pair().unwrap();
    let (proceed, connected) = std::sync::mpsc::channel();
    let (asked, request_read) = std::sync::mpsc::channel();
    let (cancelled, withdrawn) = std::sync::mpsc::channel::<()>();
    let cancel = SwitchCancel::default();
    let daemon = switch_daemon(peer, connected, move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::ChatRecoverAccount {
                idle_generation: Some(7),
                ..
            }
        ));
        asked.send(()).unwrap();
        withdrawn.recv().unwrap();
        assert!(
            read_frame::<ClientEnvelope>(peer).unwrap().is_none(),
            "cancelling ends what the client writes"
        );
        write_frame(
            peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof.clone(),
                message: ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::NotAdmitted,
                    WITHDRAWN,
                    false,
                )),
            },
        )
        .unwrap();
    });
    let switch = switch_on(stream, cancel.clone());
    proceed.send(()).unwrap();
    request_read.recv().unwrap();
    assert_eq!(cancel.cancel(), Cancelled::WhileWaiting);
    cancelled.send(()).unwrap();
    let failure = switch
        .join()
        .unwrap()
        .err()
        .expect("the switch was withdrawn");
    assert_eq!(failure.recovery, super::super::Recovery::NotAdmitted);
    assert_eq!(failure.message, WITHDRAWN);
    assert_eq!(cancel.cancel(), Cancelled::AfterAnswer);
    daemon.join().unwrap();
}

/// Only a daemon that answered says what became of a move. One whose
/// connection ends without an answer may have made it.
#[test]
fn a_move_without_an_answer_is_told_from_one_that_was_refused() {
    use ipc::{ProtocolError, ProtocolErrorCode, read_frame, write_frame};
    for answers in [true, false] {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (proceed, connected) = std::sync::mpsc::channel();
        let daemon = switch_daemon(peer, connected, move |peer, proof| {
            let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            if answers {
                let refusal = ProtocolError::new(ProtocolErrorCode::NotAdmitted, "not now", true);
                write_frame(
                    peer,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Error(refusal),
                    },
                )
                .unwrap();
            }
        });
        proceed.send(()).unwrap();
        let source = omp_card(Some(CONVERSATION), Some(host_proof("switch")));
        let mut replacement = source.clone();
        replacement.id = TerminalId::new();
        replacement.proof = None;
        let asked = Cell::new(None);
        let failure = ClientHandle::connect_on(
            crate::device::registry().primary(),
            stream,
            replacement,
            Intent::Start,
            None,
            false,
            Some(AccountMove {
                source,
                automatic: Some((7, SwitchCancel::default())),
                asked: &asked,
            }),
            None,
            |_| {},
        )
        .err()
        .expect("nothing was attached");
        assert_eq!(asked.get().is_some(), !answers, "{failure:?}");
        daemon.join().unwrap();
    }
}

/// A conversation that ran on an account with a home of its own, and the
/// session that takes it over on another.
fn moved_conversation() -> (Session, Session) {
    let mut source = omp_card(Some(CONVERSATION), Some(host_proof("switch")));
    source.launch.provider = crate::agent::Provider::Codex;
    let mut replacement = source.account_successor();
    replacement
        .launch
        .recipe
        .environment
        .insert("CODEX_HOME".into(), "/alternate-account".into());
    (source, replacement)
}

/// A move whose answer was lost is found by the conversation it opened, once
/// that has. A process shows the ID it was launched with from the start, so
/// one that is still opening the conversation, or failed to, isn't it.
#[test]
fn a_move_whose_answer_was_lost_is_found_on_its_new_account() {
    let (source, replacement) = moved_conversation();
    let successor = replacement.id;
    let shown = |ready, exited| Snapshot {
        session_id: Some(CONVERSATION.into()),
        ready,
        exited,
        ..Snapshot::default()
    };
    let looks = Arc::new(Mutex::new(VecDeque::from([
        None,
        Some(shown(false, false)),
        Some(shown(false, true)),
        Some(shown(true, true)),
        Some(shown(true, false)),
    ])));
    let given = Arc::new(AtomicBool::new(false));
    let look = {
        let (looks, given) = (Arc::clone(&looks), Arc::clone(&given));
        move || {
            assert!(!given.load(Ordering::Acquire));
            let shown = looks.lock().unwrap().pop_front();
            match shown.expect("it was found before") {
                Some(snapshot) => Ok((
                    ClientHandle::fixture(replacement.clone(), snapshot),
                    Arc::clone(&given),
                )),
                None => Err(StartFailure::retry("not hosted")),
            }
        }
    };
    let pause = Duration::from_millis(1);
    let until = Instant::now() + Duration::from_secs(60);
    let found = find_moved(&source, until, pause, || false, look).expect("it moved");
    assert_eq!(found.session().id, successor);
    assert!(given.load(Ordering::Acquire), "the window hears of it");
    assert!(looks.lock().unwrap().is_empty(), "it took an earlier one");

    let nowhere = find_moved(
        &source,
        Instant::now(),
        pause,
        || false,
        || Err(StartFailure::retry("not hosted")),
    );
    assert!(nowhere.is_none());
    let failure = |unanswered| MoveFailure {
        failure: StartFailure::retry("the background service did not answer within 70 s"),
        unanswered,
    };
    // The window keeps the original, whose account isn't called removed.
    assert_eq!(
        failure(true).of_switch().recovery,
        super::super::Recovery::Unresponsive
    );
    assert_eq!(
        failure(false).of_switch().recovery,
        super::super::Recovery::Retry
    );
}

/// A look that a daemon never answers, which ends only once the sender goes.
fn unanswered_look() -> (
    std::sync::mpsc::Sender<()>,
    impl Fn() -> Look + Send + Sync + 'static,
) {
    let (hung, answer) = std::sync::mpsc::channel::<()>();
    let answer = Mutex::new(answer);
    let look = move || {
        let _ = answer.lock().unwrap().recv();
        Err(StartFailure::retry(
            "the background service did not answer within 70 s",
        ))
    };
    (hung, look)
}

/// One look can wait more than a minute for a daemon that hangs. The search
/// ends when it is due to all the same.
#[test]
fn a_look_nobody_answers_does_not_outlast_the_search() {
    let (source, _) = moved_conversation();
    let (hung, look) = unanswered_look();
    let (done, ended) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let until = Instant::now() + Duration::from_millis(50);
        let found = find_moved(&source, until, Duration::from_millis(1), || false, look);
        let _ = done.send((found.is_some(), Instant::now() >= until));
    });
    let answer = ended.recv_timeout(Duration::from_secs(10));
    drop(hung);
    assert_eq!(answer, Ok((false, true)), "the search waited for the look");
}

/// Taking the send back ends the search, during a look and between two.
#[test]
fn cancelling_the_send_ends_the_search_for_its_conversation() {
    for during_a_look in [true, false] {
        let (source, _) = moved_conversation();
        let (hung, unanswered) = unanswered_look();
        let (looking, looked) = std::sync::mpsc::channel();
        let cancel = SwitchCancel::default();
        let withdrawn = cancel.clone();
        let (done, ended) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let hour = Duration::from_secs(3600);
            let found = find_moved(
                &source,
                Instant::now() + 2 * hour,
                hour,
                || withdrawn.cancelled(),
                move || {
                    let _ = looking.send(());
                    if during_a_look {
                        unanswered()
                    } else {
                        Err(StartFailure::retry("not hosted"))
                    }
                },
            );
            let _ = done.send(found.is_some());
        });
        looked.recv_timeout(Duration::from_secs(10)).unwrap();
        cancel.cancel();
        let answer = ended.recv_timeout(Duration::from_secs(10));
        drop(hung);
        assert_eq!(answer, Ok(false), "during a look: {during_a_look}");
    }
}

fn outdated_switch() -> StartFailure {
    StartFailure {
        message: super::super::failure::ACCOUNT_SWITCH_OUTDATED.into(),
        recovery: super::super::Recovery::NotAdmitted,
    }
}

/// A conversation a send just showed, and what it showed.
fn shown_before_a_switch() -> (ClientHandle, Arc<Snapshot>) {
    let handle = ClientHandle::fixture(
        omp_card(Some(CONVERSATION), None),
        Snapshot {
            generation: 7,
            turn_generation: 3,
            ready: true,
            selected_model: Some("one".into()),
            ..Snapshot::default()
        },
    );
    let shown = handle.snapshot();
    (handle, shown)
}

/// Publishes `edit` to what `handle` shows, as its connection would.
fn show_newer(handle: &ClientHandle, edit: impl FnOnce(&mut Snapshot)) {
    let mut next = (*handle.snapshot()).clone();
    next.generation += 1;
    edit(&mut next);
    handle.publish_snapshot_for_test(next);
}

/// The last reports of a turn can follow its end, and the send that moves the
/// conversation can come between them. It asks again by itself, from the state
/// the conversation shows by then.
#[test]
fn a_switch_asked_from_a_state_just_past_asks_again_from_the_newer_one() {
    let (handle, shown) = shown_before_a_switch();
    let mut asked = Vec::new();
    let answer = handle.ask_until_current(&shown, &SwitchCancel::default(), |generation| {
        asked.push(generation);
        if asked.len() < 3 {
            show_newer(&handle, |_| {});
            return Err(outdated_switch());
        }
        Ok("moved")
    });
    assert_eq!(answer.expect("the switch went ahead"), "moved");
    assert_eq!(asked, [7, 8, 9]);

    // One that never settles is refused in the end.
    let mut asked = 0;
    let refused = handle
        .ask_until_current(&handle.snapshot(), &SwitchCancel::default(), |_| {
            asked += 1;
            show_newer(&handle, |_| {});
            Err::<(), _>(outdated_switch())
        })
        .expect_err("it never settled");
    assert_eq!(asked, SWITCH_ASKS);
    assert_eq!(refused.message, outdated_switch().message);
}

/// The person decided on what they saw. Another turn, other settings or an
/// ended conversation is for them to look at, and any other refusal stands.
#[test]
fn a_switch_is_not_asked_again_for_a_conversation_the_person_has_not_seen() {
    let changes: [fn(&mut Snapshot); 5] = [
        |snapshot| snapshot.turn_generation += 1,
        |snapshot| snapshot.selected_model = Some("another".into()),
        |snapshot| snapshot.reasoning = Some("high".into()),
        |snapshot| snapshot.permission_mode = Some("plan".into()),
        |snapshot| snapshot.exited = true,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let (handle, shown) = shown_before_a_switch();
        let mut asked = 0;
        let refused = handle
            .ask_until_current(&shown, &SwitchCancel::default(), |_| {
                asked += 1;
                show_newer(&handle, change);
                Err::<(), _>(outdated_switch())
            })
            .expect_err("it asks nobody else");
        assert_eq!(asked, 1, "change {index}");
        assert_eq!(refused.message, outdated_switch().message);
    }

    let (handle, shown) = shown_before_a_switch();
    let mut asked = 0;
    let refused = handle
        .ask_until_current(&shown, &SwitchCancel::default(), |_| {
            asked += 1;
            show_newer(&handle, |_| {});
            Err::<(), _>(StartFailure {
                message: "This conversation has work under way.".into(),
                recovery: super::super::Recovery::NotAdmitted,
            })
        })
        .expect_err("the refusal stands");
    assert_eq!(asked, 1);
    assert_eq!(refused.message, "This conversation has work under way.");
}

/// A send taken back between two askings asks nothing more.
#[test]
fn a_switch_cancelled_before_it_is_asked_again_ends_there() {
    let (handle, shown) = shown_before_a_switch();
    let cancel = SwitchCancel::default();
    let (stream, _peer) = UnixStream::pair().unwrap();
    let (answered, refused) = std::sync::mpsc::channel();
    let asking = cancel.clone();
    let switch = thread::spawn(move || {
        let mut asked = 0;
        let ended = handle
            .ask_until_current(&shown, &asking, |_| {
                asked += 1;
                drop(asking.ask(&stream).unwrap());
                answered.send(()).unwrap();
                Err::<(), _>(outdated_switch())
            })
            .expect_err("the send was taken back");
        (asked, ended)
    });
    refused.recv().unwrap();
    // It waits for a newer state by now, or is about to.
    crate::test_timing::eventually("the switch waiting to be asked again", || {
        !cancel.0.lock().unwrap().answered
    });
    assert_eq!(cancel.cancel(), Cancelled::BeforeAsking);
    let (asked, withdrawn) = switch.join().unwrap();
    assert_eq!(asked, 1);
    assert_eq!(withdrawn.message, switch_withdrawn().message);
}

/// A cancel that comes after the daemon answered leaves the connection
/// alone, since a switch that went ahead goes on using it.
#[test]
fn a_switch_cancelled_after_its_answer_keeps_its_connection() {
    use std::io::{Read as _, Write as _};
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let cancel = SwitchCancel::default();
    drop(cancel.ask(&stream).unwrap());
    assert_eq!(cancel.cancel(), Cancelled::AfterAnswer);
    stream.write_all(b"still open").unwrap();
    let mut written = [0; 10];
    peer.read_exact(&mut written).unwrap();
    assert_eq!(&written, b"still open");
}

#[test]
fn a_partial_connect_reply_obeys_the_chat_deadline() {
    use std::io::Write;

    for bytes in [&[0, 0][..], &[0, 0, 0, 32, 0][..]] {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server.write_all(bytes).unwrap();

        let started = Instant::now();
        let result = connect_handshake(
            &mut client,
            &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
            None,
            Duration::from_millis(50),
        );

        assert!(matches!(result, Err(HandshakeError::Unanswered(_))));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}

#[test]
fn a_connected_reply_whose_body_proof_differs_from_its_envelope_is_refused() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let a = HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("previous"),
    };
    let b = HostSessionProof {
        host_incarnation: HostIncarnation::new("replacement"),
        ..a.clone()
    };
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    codec
        .write(
            &mut server,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: a,
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: b,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
    assert!(matches!(
        receive_handshake(&mut client, &mut codec, 1, None, Duration::from_millis(50)),
        Err(HandshakeError::ProofChanged(None))
    ));
}

#[test]
fn a_connected_reply_with_matching_proofs_is_accepted() {
    use crate::model::{BootId, HostIncarnation, HostSessionId};

    let a = HostSessionProof {
        host_session_id: HostSessionId::new("session"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("incarnation"),
    };
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    codec
        .write(
            &mut server,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: a.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: a,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
    assert!(matches!(
        receive_handshake(&mut client, &mut codec, 1, None, Duration::from_millis(50)),
        Ok(ServerResponse::Connected { .. })
    ));
}

#[test]
fn unproven_owner_recovery_depends_on_the_code() {
    use super::super::Recovery;
    use ipc::{ProtocolError, ProtocolErrorCode};

    for (code, recovery) in [
        (ProtocolErrorCode::UnprovenChatOwner, Recovery::RecheckOwner),
        (
            ProtocolErrorCode::UntraceableChatOwner,
            Recovery::AfterRestart,
        ),
    ] {
        let message = "A prior actor still has unverified ownership.";
        let failure = start_failure(ProtocolError::new(code, message, false));
        assert_eq!(failure.recovery, recovery);
        assert!(failure.recovery.is_blocked());
        assert_eq!(failure.message, message);
    }
    assert_eq!(
        start_failure(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "An earlier process may still run.",
            false,
        ))
        .recovery,
        Recovery::Blocked,
    );
}

#[test]
fn source_clock_advances_in_daemon_time_despite_delayed_hydration() {
    let received = Instant::now();
    // The daemon can be arbitrarily ahead of or behind the display
    // machine. Neither its epoch nor receipt time comes from UI refresh.
    for sampled_at in [1_000, u64::MAX - 60_000] {
        let clock = SourceClock::from_sample(Some(sampled_at), received).unwrap();
        assert_eq!(clock.at(received), sampled_at);
        assert_eq!(
            clock.at(received + Duration::from_secs(12)),
            sampled_at + 12_000
        );
    }
    assert!(SourceClock::from_sample(None, received).is_none());
}

#[test]
fn source_clock_never_rewinds_when_new_publications_arrive() {
    let received = Instant::now();
    let mut clock = SourceClock::from_sample(Some(10_000), received);
    SourceClock::observe(&mut clock, Some(9_000), received + Duration::from_secs(2));
    assert_eq!(clock.unwrap().at(received + Duration::from_secs(3)), 13_000);
    SourceClock::observe(&mut clock, Some(14_000), received + Duration::from_secs(3));
    assert_eq!(clock.unwrap().at(received + Duration::from_secs(4)), 15_000);
}

/// A saved terminal without a live proof, as an ended one is.
fn handoff_terminal() -> (TerminalId, Option<HostSessionProof>) {
    (TerminalId::new(), None)
}

fn handoff_proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("session"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    }
}

fn handoff_reply(
    server: &mut UnixStream,
    codec: &mut FrameCodec,
    request_id: Option<u64>,
    proof: &HostSessionProof,
    message: ServerMessage,
) {
    codec
        .write(
            server,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: proof.clone(),
                message,
            },
        )
        .unwrap();
}

fn handoff_handshake(server: &mut UnixStream, codec: &mut FrameCodec) {
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let connect: ClientEnvelope = codec.read(server).unwrap().unwrap();
    assert!(matches!(
        connect.request,
        ClientRequest::Connect {
            expected_host: None,
            ..
        }
    ));
    let proof = handoff_proof();
    handoff_reply(
        server,
        codec,
        Some(connect.request_id),
        &proof,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
    );
}

#[test]
fn handoff_batch_continues_after_a_refusal_and_an_incomplete_saved_proof() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
    let mut terminals = vec![
        handoff_terminal(),
        handoff_terminal(),
        handoff_terminal(),
        handoff_terminal(),
    ];
    terminals[1].1 = Some(HostSessionProof {
        host_session_id: crate::model::HostSessionId::new(""),
        ..handoff_proof()
    });
    let expected = [terminals[0].0, terminals[2].0, terminals[3].0];
    let (client, mut server) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        for (index, terminal_id) in expected.into_iter().enumerate() {
            let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(request.request_id, index as u64 + 2);
            assert!(
                matches!(request.request, ClientRequest::ChatCommitTerminal { terminal_id: actual } if actual == terminal_id)
            );
            assert_eq!(request.proof, Some(handoff_proof()));
            let message = if index == 0 {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "receipt refused",
                    false,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                }
            };
            handoff_reply(
                &mut server,
                &mut codec,
                Some(request.request_id),
                &handoff_proof(),
                message,
            );
        }
        assert!(codec.read::<ClientEnvelope>(&mut server).unwrap().is_none());
    });
    let results = acknowledge_terminal_handoffs_on(
        crate::control::ControlClient::from_stream(client),
        &terminals,
    );
    worker.join().unwrap();
    assert!(results[0].as_ref().unwrap_err().contains("receipt refused"));
    assert!(
        results[1]
            .as_ref()
            .unwrap_err()
            .contains("incomplete daemon proof")
    );
    assert_eq!(&results[2..], &[Ok(()), Ok(())]);
}

#[test]
fn handoff_batch_preserves_success_but_stops_using_a_failed_connection() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
    // EOF, proof changes, uncorrelated drop notices, and mismatched request
    // IDs or unexpected response types must not cause any more requests
    // on a compromised connection.
    for failure in 0..5 {
        let mut terminals = vec![
            handoff_terminal(),
            handoff_terminal(),
            handoff_terminal(),
            handoff_terminal(),
        ];
        terminals[3].1 = Some(HostSessionProof {
            host_incarnation: crate::model::HostIncarnation::new("previous"),
            ..handoff_proof()
        });
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            handoff_handshake(&mut server, &mut codec);
            let first: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            handoff_reply(
                &mut server,
                &mut codec,
                Some(first.request_id),
                &handoff_proof(),
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            );
            let second: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            if failure == 0 {
                return;
            }
            let mut proof = handoff_proof();
            if failure == 1 {
                proof.host_incarnation = crate::model::HostIncarnation::new("changed");
            }
            let (id, message) = if failure == 2 {
                (
                    None,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "dropping connection",
                        true,
                    )),
                )
            } else {
                (
                    Some(second.request_id + u64::from(failure == 3)),
                    ServerMessage::Response {
                        response: if failure == 4 {
                            ServerResponse::Listed {
                                terminals: Vec::new(),
                            }
                        } else {
                            ServerResponse::Accepted
                        },
                    },
                )
            };
            handoff_reply(&mut server, &mut codec, id, &proof, message);
            assert!(codec.read::<ClientEnvelope>(&mut server).unwrap().is_none());
        });
        let results = acknowledge_terminal_handoffs_on(
            crate::control::ControlClient::from_stream(client),
            &terminals,
        );
        worker.join().unwrap();
        assert_eq!(results[0], Ok(()));
        assert!(results[1].is_err());
        assert_eq!(results[1], results[2]);
        assert_eq!(results[3], Ok(()));
    }
}

#[test]
fn only_missing_or_refused_socket_connections_retire_the_whole_handoff_batch() {
    use crate::control::{ControlClient, ControlError};
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let terminals = [handoff_terminal(), handoff_terminal()];
    assert_eq!(
        acknowledge_terminal_handoffs_on(ControlClient::connect(&socket), &terminals),
        vec![Ok(()), Ok(())]
    );
    // Inject refusal explicitly: parallel subprocesses can briefly inherit a
    // listener before exec, so dropping it does not guarantee immediate refusal.
    assert_eq!(
        acknowledge_terminal_handoffs_on(
            Err(ControlError::Connect(io::Error::from(
                io::ErrorKind::ConnectionRefused
            ))),
            &terminals,
        ),
        vec![Ok(()), Ok(())]
    );
    for error in [
        ControlError::Connect(io::Error::from(io::ErrorKind::PermissionDenied)),
        ControlError::Connect(io::Error::from(io::ErrorKind::ConnectionReset)),
        ControlError::Configure(io::Error::from(io::ErrorKind::NotFound)),
        ControlError::ProofMismatch,
        ControlError::ConnectionClosed,
    ] {
        assert!(
            acknowledge_terminal_handoffs_on(Err(error), &terminals)
                .iter()
                .all(Result::is_err)
        );
    }
}

/// The conversation the live installation's card was showing: a UUIDv7,
/// which every identifier gate on the restore path has to accept.
const CONVERSATION: &str = "01a0ab66-21d6-7065-9fe5-95f302b669e1";

#[test]
fn exited_terminal_commit_discovers_host_but_pins_the_acknowledgement() {
    use crate::model::HostIncarnation;
    let proof = handoff_proof();
    // A persisted descriptor with no live proof still commits on the
    // discovered host, as one naming that host does. An incarnation change
    // after discovery must fail.
    for (live, changed) in [(false, false), (false, true), (true, false), (true, true)] {
        let terminal = (TerminalId::new(), live.then(|| proof.clone()));
        let (client, mut server) = UnixStream::pair().unwrap();
        let proof = proof.clone();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            codec
                .write(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(connect.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: proof.clone(),
                                resumed: Vec::new(),
                            },
                        },
                    },
                )
                .unwrap();
            let commit: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert!(matches!(
                commit.request,
                ClientRequest::ChatCommitTerminal { .. }
            ));
            let response_proof = if changed {
                HostSessionProof {
                    host_incarnation: HostIncarnation::new("replacement"),
                    ..proof
                }
            } else {
                proof
            };
            codec
                .write(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(commit.request_id),
                        proof: response_proof,
                        message: ServerMessage::Response {
                            response: ServerResponse::Accepted,
                        },
                    },
                )
                .unwrap();
        });
        let result = acknowledge_terminal_handoffs_on(
            crate::control::ControlClient::from_stream(client),
            &[terminal],
        );
        worker.join().unwrap();
        assert_eq!(result[0].is_err(), changed);
    }
}

#[test]
fn a_replacement_daemon_retires_the_previous_daemons_handoff() {
    use crate::model::HostIncarnation;
    let previous = HostSessionProof {
        host_incarnation: HostIncarnation::new("previous"),
        ..handoff_proof()
    };
    let replacement = HostSessionProof {
        host_incarnation: HostIncarnation::new("replacement"),
        ..handoff_proof()
    };
    // A closed card saved before its daemon was replaced still carries the
    // previous daemon's identity; its receipt went away with that daemon.
    let terminal = (TerminalId::new(), Some(previous));
    let (client, mut server) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        // Pinning the previous identity would only draw a refusal.
        assert!(matches!(
            connect.request,
            ClientRequest::Connect {
                expected_host: None,
                ..
            }
        ));
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(connect.request_id),
                    proof: replacement.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: replacement,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
        // Nothing more is asked of a daemon that never held the receipt.
        codec.read::<ClientEnvelope>(&mut server).unwrap()
    });
    assert_eq!(
        acknowledge_terminal_handoffs_on(
            crate::control::ControlClient::from_stream(client),
            &[terminal],
        ),
        vec![Ok(())]
    );
    assert!(worker.join().unwrap().is_none());
}

#[test]
fn selecting_then_leaving_fences_queued_wakes_and_old_wire_observations() {
    let mut observed = OutputObservation::default();
    let (wake, queued) = crossbeam_channel::unbounded();
    // Hidden output queues a wake, but selection acknowledges before it runs.
    assert!(observed.observe(0));
    wake.send(Wake::Observed).unwrap();
    let epoch = observed.begin_acknowledgement();
    assert_eq!(epoch, 1);
    // The worktree is hidden again when the pre-selection wake executes.
    assert!(matches!(queued.recv().unwrap(), Wake::Observed));
    assert!(
        !observed.take(),
        "selection must consume the old unread edge"
    );
    // An already-written daemon frame can arrive after the queued wake.
    assert!(!observed.observe(0));
    assert!(
        !observed.take(),
        "old wire output must not resurrect unread"
    );
    assert!(observed.observe(epoch));
    assert!(
        !observed.observe(epoch),
        "fresh output coalesces until drained"
    );
    assert!(!observed.observe(0));
    assert!(
        observed.take(),
        "rejecting old output must preserve fresh output"
    );
    assert!(!observed.take());
    // A stale queued wake may consume fresh output; its matching wake must
    // then be harmless, rather than produce a second unread transition.
    assert!(observed.observe(epoch));
    wake.send(Wake::Observed).unwrap();
    let next_epoch = observed.begin_acknowledgement();
    assert!(next_epoch > epoch);
    assert!(observed.observe(next_epoch));
    wake.send(Wake::Observed).unwrap();
    assert!(matches!(queued.recv().unwrap(), Wake::Observed));
    assert!(observed.take());
    assert!(matches!(queued.recv().unwrap(), Wake::Observed));
    assert!(!observed.take());
}

#[test]
fn activity_wake_coalesces_until_consumed_and_fences_stale_attach_edges() {
    use crate::agent::background::{Task, Tasks};
    let mut activity = ActivityObservation {
        generation: 5,
        state: ActivityState::Working,
        background: None,
        pending: false,
    };
    assert!(!activity.observe(4, ActivityState::Idle, None));
    assert_eq!(activity.take(), (ActivityState::Working, None));
    assert!(activity.observe(6, ActivityState::Waiting, None));
    assert!(!activity.observe(7, ActivityState::Idle, None));
    assert_eq!(activity.take(), (ActivityState::Idle, None));
    assert!(!activity.observe(8, ActivityState::Idle, None));
    assert!(activity.observe(9, ActivityState::Working, None));
    assert_eq!(activity.take(), (ActivityState::Working, None));
    // The same status can come to be about another command.
    let left = |command: &str| {
        Some(Background {
            tasks: Tasks::new([Task::new(None, command, true)]),
            ..Default::default()
        })
    };
    assert!(activity.observe(10, ActivityState::LeftRunning, left("cargo build")));
    assert!(!activity.observe(11, ActivityState::LeftRunning, left("cargo test")));
    assert_eq!(
        activity.take(),
        (ActivityState::LeftRunning, left("cargo test"))
    );
    assert!(!activity.observe(12, ActivityState::LeftRunning, left("cargo test")));
}

/// A hidden conversation's row learns its schedule from these edges, which
/// may race its attachment snapshot: the latest generation wins, and an
/// edge that repeats what is held wakes nothing.
#[test]
fn schedule_edges_keep_the_latest_and_wake_only_on_change() {
    use super::super::{Schedule, Wakeup};
    let looping = Schedule {
        wakeup: Some(Wakeup {
            at: 60_000,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut schedule = ScheduleObservation::new(5, looping.clone());
    assert!(
        !schedule.observe(4, Schedule::default()),
        "an edge older than the attachment snapshot is fenced"
    );
    assert_eq!(schedule.schedule, looping);
    assert!(!schedule.observe(6, looping.clone()));
    assert!(schedule.observe(7, Schedule::default()));
    assert!(schedule.schedule.is_empty());
    assert!(!schedule.observe(6, looping));
    assert!(schedule.schedule.is_empty());
}

#[test]
fn pane_first_send_keeps_its_basis_and_candidate_while_publication_is_pending() {
    use ipc::{
        ClientEnvelope, ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    let source = omp_card(None, None);
    let mut candidate = source.clone();
    candidate.id = TerminalId::new();
    let pane = ipc::PaneChatStart {
        registry: crate::workspace_model::NO_REGISTRY,
        card: crate::model::CardId::new(),
        source,
        allow_local: false,
    };
    let expected_pane = pane.clone();
    let expected_candidate = candidate.clone();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server = thread::spawn(move || {
        let proof = host_proof("pane-start");
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            },
        )
        .unwrap();
        for (code, retryable, message) in [
            (ProtocolErrorCode::QueueFull, true, "Pane not yet published"),
            (
                ProtocolErrorCode::InvalidRequest,
                false,
                "Pane claimed elsewhere",
            ),
        ] {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert!(
                matches!(request.request, ClientRequest::ChatStartInPane { pane, session, .. }
                if pane == expected_pane && session == expected_candidate)
            );
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Error(ProtocolError::new(code, message, retryable)),
                },
            )
            .unwrap();
        }
        assert!(
            read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
            "a definitive lost claim must not be retried"
        );
    });
    let failure = ClientHandle::connect_on_with_pane(
        crate::device::registry().primary(),
        stream,
        candidate,
        Intent::Start,
        None,
        false,
        None,
        None,
        Some(PaneConnection::FirstSend(pane)),
        |_| {},
    )
    .err()
    .expect("the fixture refuses admission");
    assert_eq!(failure.message, "Pane claimed elsewhere");
    server.join().unwrap();
}

/// The live installation's own card: a native OMP conversation whose
/// persisted launch names its session directory and nothing else.
fn omp_card(conversation: Option<&str>, proof: Option<HostSessionProof>) -> Session {
    Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe: crate::model::LaunchRecipe {
                unset_environment: Default::default(),
                program: "omp".into(),
                arguments: vec![
                    "--session-dir".into(),
                    "/home/user/.omp/agent/sessions/native".into(),
                ],
                working_directory: "/".into(),
                environment: BTreeMap::new(),
            },
            session_id: conversation.map(str::to_owned),
            draft_model: None,
        },
        proof,
        terminal: None,
    }
}

fn durable_owned_codex_card() -> Session {
    let previous = host_proof("previous");
    let mut source = omp_card(None, Some(previous.clone()));
    source.launch.provider = crate::agent::Provider::Codex;
    source.launch.recipe.program = "codex".into();
    source.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
    assert!(source.claim_owned_codex_listener(std::path::Path::new("/run/test-native"), &previous));
    source.launch.session_id = Some(CONVERSATION.into());
    source.native_continuity = super::super::NativeContinuity::Durable {
        provider_version: "0.100.0".into(),
    };
    source
}

/// Runs the restore negotiation against a daemon that answers the upgrade
/// lineage question with `answer`, and returns what it was asked.
fn negotiate(
    live: &HostSessionProof,
    session: Session,
    answer: ServerMessage,
) -> (Result<ClientRequest, StartFailure>, ClientRequest) {
    let (outcome, request, _) = negotiate_with_recovery(live, session, answer);
    (outcome, request)
}

#[test]
fn proofless_restore_attaches_the_exact_hosted_writer() {
    let live = host_proof("live");
    for durable in [false, true] {
        for named in [false, true] {
            let mut saved = omp_card(named.then_some(CONVERSATION), None);
            if durable {
                saved.native_continuity = super::super::NativeContinuity::Durable {
                    provider_version: "test".into(),
                };
            }
            let mut hosted = saved.clone();
            hosted.proof = Some(live.clone());
            hosted.launch.session_id = Some(CONVERSATION.into());
            let (outcome, asked) = negotiate(
                &live,
                saved,
                ServerMessage::Response {
                    response: ServerResponse::ChatListed {
                        sessions: vec![hosted.clone()],
                    },
                },
            );
            assert!(matches!(asked, ClientRequest::ChatList));
            assert!(
                matches!(outcome, Ok(ClientRequest::ChatAttach { session }) if session == hosted)
            );
        }
    }
}

#[test]
fn a_lost_codex_resume_reply_attaches_its_allocated_listener() {
    let live = host_proof("live");
    let mut saved = omp_card(Some(CONVERSATION), None);
    saved.launch.provider = crate::agent::Provider::Codex;
    saved.launch.recipe.program = "codex".into();
    saved.launch.recipe.arguments = ["resume", CONVERSATION, "--remote", "unix://"]
        .map(String::from)
        .into();
    let mut hosted = saved.clone();
    assert!(hosted.claim_owned_codex_listener_for_unserved_thread(
        std::path::Path::new("/run/test-native"),
        &live,
    ));
    hosted.proof = Some(live.clone());
    for conflict in 0..5 {
        let mut advertised = hosted.clone();
        match conflict {
            0 => {}
            1 => advertised.launch.session_id = Some("other-thread".into()),
            2 => advertised.launch.recipe.arguments.push("--search".into()),
            3 => advertised.launch.recipe.working_directory = "/other".into(),
            4 => advertised.proof = Some(host_proof("stale")),
            _ => unreachable!(),
        }
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = live.clone();
        let worker = thread::spawn(move || {
            let envelope: ClientEnvelope = ipc::read_frame(&mut server).unwrap().unwrap();
            assert!(matches!(envelope.request, ClientRequest::ChatList));
            ipc::write_frame(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(envelope.request_id),
                    proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ChatListed {
                            sessions: vec![advertised],
                        },
                    },
                },
            )
            .unwrap();
        });
        let result = restore(
            &mut client,
            &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
            &mut 1,
            &live,
            saved.clone(),
            &mut None,
            &mut None,
            Intent::RetryStart,
            Capabilities::default(),
            None,
            &|_| {},
        );
        worker.join().unwrap();
        if conflict == 0 {
            assert!(
                matches!(result, Ok(ClientRequest::ChatAttach { session }) if session == hosted)
            );
        } else {
            assert!(
                result.is_err(),
                "a changed identity must not attach or restart: {conflict}"
            );
        }
    }
}

#[test]
fn proofless_restore_refuses_a_conflicting_hosted_identity() {
    let live = host_proof("live");
    let saved = omp_card(Some(CONVERSATION), None);
    let mut hosted = saved.clone();
    hosted.proof = Some(live.clone());
    for conflict in 0..4 {
        let mut other = hosted.clone();
        match conflict {
            0 => other.proof = Some(host_proof("stale")),
            1 => other.launch.provider = crate::agent::Provider::Claude,
            2 => other.launch.recipe.working_directory = "/other".into(),
            _ => other.launch.session_id = Some("other-conversation".into()),
        }
        let (outcome, _) = negotiate(
            &live,
            saved.clone(),
            ServerMessage::Response {
                response: ServerResponse::ChatListed {
                    sessions: vec![other],
                },
            },
        );
        assert!(
            outcome.is_err(),
            "identity conflict must not start or attach"
        );
    }
}

#[test]
fn proofless_restore_without_a_hosted_writer_preserves_restart_policy() {
    let live = host_proof("live");
    for durable in [false, true] {
        let mut saved = omp_card(Some(CONVERSATION), None);
        if durable {
            saved.native_continuity = super::super::NativeContinuity::Durable {
                provider_version: "test".into(),
            };
        }
        let (outcome, _) = negotiate(
            &live,
            saved,
            ServerMessage::Response {
                response: ServerResponse::ChatListed { sessions: vec![] },
            },
        );
        if durable {
            assert!(outcome.is_err(), "uncertain durable work must not restart");
        } else {
            assert!(matches!(outcome, Ok(ClientRequest::ChatStart { .. })));
        }
    }
}

#[test]
fn failed_saved_claude_restore_sends_no_start_request() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let live = host_proof("current");
    let mut source = omp_card(Some(CONVERSATION), Some(host_proof("old")));
    source.launch.provider = crate::agent::Provider::Claude;
    source.launch.recipe.program = "must-not-run".into();
    source.launch.recipe.arguments.clear();
    let expected = source.clone();
    let worker = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for step in 0..2 {
            let request: ClientEnvelope = ipc::read_frame(&mut peer).unwrap().unwrap();
            let message = match (step, request.request) {
                (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: live.clone(),
                        resumed: Vec::new(),
                    },
                },
                (1, ClientRequest::ResolveUpgradeChat { source }) if source == expected => {
                    ServerMessage::Error(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::TerminalUnavailable,
                        "Exact history is unavailable",
                        false,
                    ))
                }
                other => panic!("Unexpected saved history request: {other:?}"),
            };
            ipc::write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: live.clone(),
                    message,
                },
            )
            .unwrap();
        }
        let extra: Option<ClientEnvelope> = ipc::read_frame(&mut peer).unwrap();
        assert!(extra.is_none(), "a failed restore must not send ChatStart");
    });
    let result = ClientHandle::connect_on(
        crate::device::registry().primary(),
        stream,
        source,
        Intent::Restore,
        None,
        false,
        None,
        None,
        |_| {},
    );
    assert!(result.is_err());
    worker.join().unwrap();
}

/// A retained Claude card whose helper no daemon hosts asks the daemon for
/// a proved successor, and the answer decides what the card does.
fn resume_stranded(
    source: Session,
    answer: impl FnOnce(&Session) -> ServerMessage + Send + 'static,
) -> (Result<ClientRequest, StartFailure>, Option<Session>, usize) {
    resume_stranded_with_wake(source, answer, &|_| {})
}

fn resume_stranded_with_wake(
    source: Session,
    answer: impl FnOnce(&Session) -> ServerMessage + Send + 'static,
    wake: &dyn Fn(Wake),
) -> (Result<ClientRequest, StartFailure>, Option<Session>, usize) {
    resume_stranded_exchange(source, answer, |_, _, _| unreachable!(), wake)
}

fn resume_stranded_exchange(
    source: Session,
    answer: impl FnOnce(&Session) -> ServerMessage + Send + 'static,
    mut page: impl FnMut(TerminalId, uuid::Uuid, u32) -> ServerMessage + Send + 'static,
    wake: &dyn Fn(Wake),
) -> (Result<ClientRequest, StartFailure>, Option<Session>, usize) {
    let live = host_proof("current");
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_proof = live.clone();
    let expected = source.clone();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let mut answer = Some(answer);
        let mut asked = 0;
        while let Ok(Some(request)) = codec.read::<ClientEnvelope>(&mut server) {
            asked += 1;
            let message = match request.request {
                ClientRequest::ChatList => ServerMessage::Response {
                    response: ServerResponse::ChatListed { sessions: vec![] },
                },
                ClientRequest::ResolveUpgradeChat { source } if source == expected => {
                    ServerMessage::Error(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::TerminalUnavailable,
                        "The durable native holder is unavailable",
                        false,
                    ))
                }
                ClientRequest::ChatPrepareResumeWithQueue { source } if source == expected => {
                    match (answer.take().unwrap())(&source) {
                        ServerMessage::Response {
                            response: ServerResponse::ChatResumePrepared { session },
                        } => ServerMessage::Response {
                            response: ServerResponse::ChatResumePreparedWithQueue {
                                source: source.id,
                                queued: None,
                                prepared: Ok(session),
                            },
                        },
                        message => message,
                    }
                }
                ClientRequest::ChatReadExitedQueuePage {
                    source,
                    receipt,
                    offset,
                } => page(source, receipt, offset),
                other => panic!("unexpected stranded-card request: {other:?}"),
            };
            codec
                .write(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(request.request_id),
                        proof: server_proof.clone(),
                        message,
                    },
                )
                .unwrap();
        }
        asked
    });
    let mut resumed = None;
    let result = restore(
        &mut client,
        &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
        &mut 2,
        &live,
        source,
        &mut None,
        &mut resumed,
        Intent::Restore,
        Capabilities::default(),
        None,
        wake,
    );
    drop(client);
    (result, resumed, worker.join().unwrap())
}

fn stranded_claude(session_id: Option<&str>) -> Session {
    stranded(crate::agent::Provider::Claude, session_id)
}

/// A card whose conversation ran in a helper under an earlier daemon.
fn stranded(provider: crate::agent::Provider, session_id: Option<&str>) -> Session {
    let mut source = omp_card(session_id, Some(host_proof("previous")));
    source.launch.provider = provider;
    source.launch.recipe.program = provider.executable().into();
    source.launch.recipe.arguments = vec!["--model".into(), "haiku".into()];
    source.native_continuity = super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(source.has_valid_native_continuity());
    source
}

/// Each provider whose conversations run in helpers, and one it can name.
fn retained_conversations() -> [(crate::agent::Provider, &'static str); 4] {
    use crate::agent::Provider::{Antigravity, Claude, Muse, Omp};
    const NAMED: &str = "6f1f6f1e-4a4b-4c4d-8e8f-909192939495";
    [
        (Claude, NAMED),
        (Omp, NAMED),
        (Antigravity, NAMED),
        (Muse, "a-name-of-muse"),
    ]
}

#[test]
fn an_explicit_shared_pane_resume_does_not_fall_back_to_history() {
    use ipc::{read_frame, write_frame};

    let proof = host_proof("current");
    let mut source = stranded_claude(Some("47d6f073-b155-43da-a632-208e22b41f2e"));
    source.proof = Some(proof.clone());
    let origin = ipc::PaneResumeOrigin {
        registry: uuid::Uuid::new_v4(),
        card: crate::model::CardId::new(),
        source: source.clone(),
    };
    let expected = origin.clone();
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let connect: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(connect.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            },
        )
        .unwrap();
        let prepare: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(prepare.request,
            ClientRequest::ChatPreparePaneResume { origin, source, with_queue: true }
                if *origin == expected && source == expected.source
        ));
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(prepare.request_id),
                proof,
                message: ServerMessage::Response {
                    response: ServerResponse::ChatResumePreparedWithQueue {
                        source: expected.source.id,
                        queued: None,
                        prepared: Err(ipc::ProtocolError::new(
                            ipc::ProtocolErrorCode::TerminalUnavailable,
                            "The pane moved on",
                            true,
                        )),
                    },
                },
            },
        )
        .unwrap();
        assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
    });
    let failure = ClientHandle::connect_on_with_pane(
        crate::device::registry().primary(),
        stream,
        source,
        Intent::Resume,
        None,
        false,
        None,
        None,
        Some(PaneConnection::Resume(origin)),
        |_| {},
    )
    .err()
    .expect("the stale pane request must fail");
    assert!(failure.message.contains("The pane moved on"));
    server.join().unwrap();
}

fn exited_queue_fixture(source: &Session, count: usize, text: &str) -> crate::chat::ExitedQueue {
    crate::chat::ExitedQueue {
        messages: (0..count)
            .map(|index| crate::chat::QueuedMessage {
                id: format!("held-{index}"),
                text: text.into(),
                editable: true,
                delivery: Default::default(),
                attachments: Vec::new(),
            })
            .collect(),
        account_scope: None,
        confirmed_session: source.launch.session_id.clone(),
    }
}

fn queue_page(receipt: uuid::Uuid, bytes: &[u8], offset: usize) -> ipc::ExitedQueuePage {
    let end = (offset + ipc::EXITED_QUEUE_PAGE_BYTES).min(bytes.len());
    ipc::ExitedQueuePage {
        receipt,
        total: bytes.len() as u32,
        offset: offset as u32,
        bytes: bytes[offset..end].to_vec(),
    }
}

#[test]
fn direct_same_id_start_waits_for_the_exact_queue_and_keeps_it_on_start_refusal() {
    for fail_queue in [false, true] {
        let proof = handoff_proof();
        let source = omp_card(Some(CONVERSATION), Some(proof.clone()));
        let expected = source.clone();
        let id = source.id;
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            handoff_handshake(&mut server, &mut codec);
            let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(read.proof, Some(proof.clone()));
            assert_eq!(
                read.request,
                ClientRequest::ChatReadExitedQueue {
                    source: expected.clone(),
                    execution: None,
                }
            );
            let refuse = |message| {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    message,
                    true,
                ))
            };
            let response = if fail_queue {
                refuse("The exact queue read can be retried")
            } else {
                let queue = exited_queue_fixture(&expected, 1, &"x".repeat(20 * 1024));
                let bytes = postcard::to_allocvec(&queue).unwrap();
                ServerMessage::Response {
                    response: ServerResponse::ChatExitedQueue {
                        source: id,
                        queued: Some(queue_page(uuid::Uuid::new_v4(), &bytes, 0)),
                    },
                }
            };
            handoff_reply(
                &mut server,
                &mut codec,
                Some(read.request_id),
                &proof,
                response,
            );
            let start: Option<ClientEnvelope> = codec.read(&mut server).unwrap();
            if fail_queue {
                assert!(start.is_none(), "a failed queue read must not send Start");
                return;
            }
            let start = start.unwrap();
            assert!(matches!(
                start.request, ClientRequest::ChatStart { session, .. } if session == expected
            ));
            handoff_reply(
                &mut server,
                &mut codec,
                Some(start.request_id),
                &proof,
                refuse("The successor could not start"),
            );
        });
        let (send, received) = std::sync::mpsc::channel();
        let failure = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            source,
            Intent::Start,
            None,
            false,
            None,
            None,
            move |wake| {
                if let Wake::ExitedQueue(source, messages) = wake {
                    let _ = send.send((source, messages));
                }
            },
        )
        .err()
        .unwrap();
        if fail_queue {
            assert!(failure.message.contains("exact queue read can be retried"));
            assert!(received.try_recv().is_err());
        } else {
            assert!(failure.message.contains("successor could not start"));
            let (source, queue) = received.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(source, id);
            assert_eq!(queue[0].text, "x".repeat(20 * 1024));
        }
        worker.join().unwrap();
    }
}

#[test]
fn acp_sign_in_resume_keeps_its_pane_and_learns_an_unnamed_conversation() {
    for saved_id in [Some(CONVERSATION), None] {
        let proof = handoff_proof();
        let mut source = omp_card(saved_id, Some(proof.clone()));
        source.launch.provider = crate::agent::Provider::Antigravity;
        source.launch.recipe.program = "agy".into();
        source.launch.recipe.arguments.clear();
        let expected = source.clone();
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            handoff_handshake(&mut server, &mut codec);
            let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(
                read.request,
                ClientRequest::ChatReadExitedQueue {
                    source: expected.clone(),
                    execution: None,
                }
            );
            handoff_reply(
                &mut server,
                &mut codec,
                Some(read.request_id),
                &proof,
                ServerMessage::Response {
                    response: ServerResponse::ChatExitedQueue {
                        source: expected.id,
                        queued: None,
                    },
                },
            );
            let resume: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert!(matches!(
                resume.request,
                ClientRequest::ChatResumeDirect { source, .. } if source == expected
            ));
            let mut session = expected;
            session.launch.session_id = Some(CONVERSATION.into());
            handoff_reply(
                &mut server,
                &mut codec,
                Some(resume.request_id),
                &proof,
                ServerMessage::Response {
                    response: ServerResponse::ChatAttached {
                        session,
                        snapshot: Snapshot {
                            session_id: Some(CONVERSATION.into()),
                            ready: true,
                            ..Snapshot::default()
                        },
                    },
                },
            );
        });
        let id = source.id;
        let handle = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            source,
            Intent::Resume,
            None,
            false,
            None,
            None,
            |_| {},
        )
        .unwrap();
        assert_eq!(handle.session().id, id);
        assert_eq!(handle.attached_session_id(), Some(CONVERSATION));
        worker.join().unwrap();
    }
}

#[test]
fn a_hidden_native_reader_finishes_the_prior_queue_before_reading_a_new_exit() {
    let source = omp_card(Some(CONVERSATION), None);
    let id = source.id;
    let mut expected_prior = source.clone();
    expected_prior.proof = Some(handoff_proof());
    let mut expected_replacement = expected_prior.clone();
    expected_replacement.native_continuity = super::super::NativeContinuity::Durable {
        provider_version: "replacement-version".into(),
    };
    let replacement_source = expected_replacement.clone();
    let (client, mut server) = UnixStream::pair().unwrap();
    let (end_tx, end_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let proof = handoff_proof();
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { mut session, .. } = start.request else {
            panic!("expected native start");
        };
        session.proof = Some(proof.clone());
        handoff_reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            &proof,
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session: session.clone(),
                    snapshot: Snapshot::default(),
                },
            },
        );
        end_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let execution = uuid::Uuid::new_v4();
        handoff_reply(
            &mut server,
            &mut codec,
            None,
            &proof,
            ServerMessage::ChatQueueEnded {
                source: session.clone(),
                execution,
                current: false,
            },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert_eq!(read.proof, Some(proof.clone()));
        assert_eq!(
            read.request,
            ClientRequest::ChatReadExitedQueue {
                source: session.clone(),
                execution: Some(execution),
            }
        );
        let queue = exited_queue_fixture(&session, 3, &"ø".repeat(384 * 1024));
        let bytes = postcard::to_allocvec(&queue).unwrap();
        let receipt = uuid::Uuid::new_v4();
        let replacement = uuid::Uuid::new_v4();
        handoff_reply(
            &mut server,
            &mut codec,
            None,
            &proof,
            ServerMessage::ChatQueueEnded {
                source: replacement_source.clone(),
                execution: replacement,
                current: true,
            },
        );
        // A runtime completion can be sent both by the attachment path and
        // the worker observer. Ignore a duplicate even after another receipt
        // was announced while the first read was in progress.
        handoff_reply(
            &mut server,
            &mut codec,
            None,
            &proof,
            ServerMessage::ChatQueueEnded {
                source: session.clone(),
                execution,
                current: false,
            },
        );
        handoff_reply(
            &mut server,
            &mut codec,
            Some(read.request_id),
            &proof,
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueue {
                    source: id,
                    queued: Some(queue_page(receipt, &bytes, 0)),
                },
            },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert_eq!(read.proof, Some(proof.clone()));
        assert_eq!(
            read.request,
            ClientRequest::ChatReadExitedQueuePage {
                source: id,
                receipt,
                offset: ipc::EXITED_QUEUE_PAGE_BYTES as u32,
            }
        );
        handoff_reply(
            &mut server,
            &mut codec,
            Some(read.request_id),
            &proof,
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueuePage {
                    source: id,
                    page: queue_page(receipt, &bytes, ipc::EXITED_QUEUE_PAGE_BYTES),
                },
            },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert_eq!(read.proof, Some(proof.clone()));
        assert_eq!(
            read.request,
            ClientRequest::ChatReadExitedQueue {
                source: replacement_source.clone(),
                execution: Some(replacement),
            }
        );
        let next =
            postcard::to_allocvec(&exited_queue_fixture(&replacement_source, 1, "replacement"))
                .unwrap();
        handoff_reply(
            &mut server,
            &mut codec,
            Some(read.request_id),
            &proof,
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueue {
                    source: id,
                    queued: Some(queue_page(uuid::Uuid::new_v4(), &next, 0)),
                },
            },
        );
    });
    let (send, received) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        source,
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            if let Wake::CompletedQueue {
                source,
                messages,
                current,
            } = wake
            {
                let _ = send.send((*source, messages, current));
            }
        },
    )
    .unwrap();
    end_tx.send(()).unwrap();
    let (source, messages, current) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(source, expected_prior);
    assert!(!current);
    assert_eq!(messages.len(), 3);
    assert!(
        messages
            .iter()
            .all(|message| message.text == "ø".repeat(384 * 1024))
    );
    let (source, messages, current) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(source, expected_replacement);
    assert!(current);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text, "replacement");
    assert!(
        !handle.snapshot().exited,
        "the hidden body supplied no exit presentation"
    );
    worker.join().unwrap();
}

#[test]
fn a_refused_completed_queue_page_allows_exact_recovery_after_reattach() {
    let proof = handoff_proof();
    let source = omp_card(Some(CONVERSATION), Some(proof.clone()));
    let id = source.id;
    let execution = uuid::Uuid::new_v4();
    let receipt = uuid::Uuid::new_v4();
    let queue = exited_queue_fixture(&source, 1, &"ø".repeat(ipc::EXITED_QUEUE_PAGE_BYTES / 2));
    let bytes = Arc::new(postcard::to_allocvec(&queue).unwrap());
    assert!(bytes.len() > ipc::EXITED_QUEUE_PAGE_BYTES);

    for refuse in [true, false] {
        let (client, mut server) = UnixStream::pair().unwrap();
        let (done, release) = std::sync::mpsc::channel();
        let proof = proof.clone();
        let expected = source.clone();
        let bytes = bytes.clone();
        let worker = thread::spawn(move || {
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            handoff_handshake(&mut server, &mut codec);
            let reply = |server: &mut UnixStream, codec: &mut FrameCodec, request_id, message| {
                handoff_reply(server, codec, request_id, &proof, message);
            };
            let attach: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(
                attach.request,
                ClientRequest::ChatAttach {
                    session: expected.clone()
                }
            );
            reply(
                &mut server,
                &mut codec,
                None,
                ServerMessage::ChatQueueEnded {
                    source: expected.clone(),
                    execution,
                    current: false,
                },
            );
            reply(
                &mut server,
                &mut codec,
                Some(attach.request_id),
                ServerMessage::Response {
                    response: ServerResponse::ChatAttached {
                        session: expected.clone(),
                        snapshot: Snapshot::default(),
                    },
                },
            );
            let first: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(first.proof, Some(proof.clone()));
            assert_eq!(
                first.request,
                ClientRequest::ChatReadExitedQueue {
                    source: expected,
                    execution: Some(execution),
                }
            );
            reply(
                &mut server,
                &mut codec,
                Some(first.request_id),
                ServerMessage::Response {
                    response: ServerResponse::ChatExitedQueue {
                        source: id,
                        queued: Some(queue_page(receipt, &bytes, 0)),
                    },
                },
            );
            let next: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(
                next.request,
                ClientRequest::ChatReadExitedQueuePage {
                    source: id,
                    receipt,
                    offset: ipc::EXITED_QUEUE_PAGE_BYTES as u32,
                }
            );
            let reply = if refuse {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    "The held input page expired",
                    true,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::ChatExitedQueuePage {
                        source: id,
                        page: queue_page(receipt, &bytes, ipc::EXITED_QUEUE_PAGE_BYTES),
                    },
                }
            };
            handoff_reply(
                &mut server,
                &mut codec,
                Some(next.request_id),
                &proof,
                reply,
            );
            // A refusal must reach the caller before any socket EOF.
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        });
        let (send, receive) = std::sync::mpsc::channel();
        let handle = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            source.clone(),
            Intent::Restore,
            None,
            false,
            None,
            None,
            move |wake| {
                if matches!(wake, Wake::CompletedQueue { .. } | Wake::Disconnected(_)) {
                    let _ = send.send(wake);
                }
            },
        )
        .unwrap();
        match receive.recv_timeout(Duration::from_secs(5)).unwrap() {
            Wake::Disconnected(error) if refuse => {
                assert!(error.contains("The held input page expired"), "{error}");
                assert!(error.contains("Reconnect to retry"), "{error}");
            }
            Wake::CompletedQueue {
                source: recovered,
                messages,
                current: false,
            } if !refuse => {
                assert_eq!(*recovered, source);
                assert_eq!(messages, queue.messages);
            }
            other => panic!(
                "unexpected completed queue event {:?}",
                std::mem::discriminant(&other)
            ),
        }
        drop(handle);
        done.send(()).unwrap();
        worker.join().unwrap();
    }
}

#[test]
fn a_retired_queue_larger_than_one_frame_arrives_complete_before_the_wake() {
    let source = stranded_claude(Some(CONVERSATION));
    let pending = exited_queue_fixture(&source, 9, &"é".repeat(480 * 1024));
    let bytes = postcard::to_allocvec(&pending).unwrap();
    let expected = pending.messages;
    let complete = std::cell::Cell::new(false);
    assert!(bytes.len() > ipc::MAX_FRAME_BYTES);
    let receipt = uuid::Uuid::new_v4();
    let first = queue_page(receipt, &bytes, 0);
    let last_offset = std::cell::Cell::new(0);
    let id = source.id;
    let (result, successor, asked) = resume_stranded_exchange(
        source.clone(),
        move |source| ServerMessage::Response {
            response: ServerResponse::ChatResumePreparedWithQueue {
                source: source.id,
                queued: Some(first),
                prepared: Err(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    "The successor could not start",
                    true,
                )),
            },
        },
        move |source, actual, offset| {
            assert_eq!(source, id);
            assert_eq!(actual, receipt);
            let previous = last_offset.replace(offset);
            assert_eq!(
                offset as usize,
                previous as usize + ipc::EXITED_QUEUE_PAGE_BYTES
            );
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueuePage {
                    source,
                    page: queue_page(receipt, &bytes, offset as usize),
                },
            }
        },
        &|wake| {
            if let Wake::ExitedQueue(source, messages) = wake {
                assert_eq!(source, id);
                assert_eq!(messages, expected);
                assert!(!complete.replace(true));
            }
        },
    );
    assert!(complete.get());
    assert!(
        result
            .unwrap_err()
            .message
            .contains("The successor could not start")
    );
    assert_eq!(successor, None);
    assert!(asked >= 5);
}

#[test]
fn a_mismatched_retired_queue_page_cannot_wake_the_pane_with_partial_input() {
    let source = stranded_claude(Some(CONVERSATION));
    let pending = exited_queue_fixture(&source, 3, &"x".repeat(768 * 1024));
    let bytes = postcard::to_allocvec(&pending).unwrap();
    let receipt = uuid::Uuid::new_v4();
    let first = queue_page(receipt, &bytes, 0);
    let (result, successor, _) = resume_stranded_exchange(
        source,
        move |source| ServerMessage::Response {
            response: ServerResponse::ChatResumePreparedWithQueue {
                source: source.id,
                queued: Some(first),
                prepared: Ok(source.clone()),
            },
        },
        move |source, _, offset| ServerMessage::Response {
            response: ServerResponse::ChatExitedQueuePage {
                source,
                page: queue_page(uuid::Uuid::new_v4(), &bytes, offset as usize),
            },
        },
        &|wake| {
            assert!(!matches!(wake, Wake::ExitedQueue(..)));
        },
    );
    assert!(
        result
            .unwrap_err()
            .message
            .contains("invalid retired input queue")
    );
    assert_eq!(successor, None);
}

#[test]
fn an_exited_queue_reaches_the_window_even_when_resume_preparation_fails() {
    let source = stranded_claude(Some(CONVERSATION));
    let queued = std::cell::RefCell::new(None);
    let (result, successor, _) = resume_stranded_with_wake(
        source.clone(),
        |source| ServerMessage::Response {
            response: ServerResponse::ChatResumePreparedWithQueue {
                source: source.id,
                queued: {
                    let mut queue = exited_queue_fixture(source, 1, "Check the migration");
                    queue.messages[0].id = "held-final".into();
                    let bytes = postcard::to_allocvec(&queue).unwrap();
                    Some(queue_page(uuid::Uuid::new_v4(), &bytes, 0))
                },
                prepared: Err(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    "The successor could not start",
                    true,
                )),
            },
        },
        &|wake| {
            if let Wake::ExitedQueue(source, messages) = wake {
                *queued.borrow_mut() = Some((source, messages[0].text.clone()));
            }
        },
    );
    assert_eq!(
        queued.into_inner(),
        Some((source.id, "Check the migration".into()))
    );
    assert_eq!(successor, None);
    assert!(
        result
            .unwrap_err()
            .message
            .contains("The successor could not start")
    );
}

#[test]
fn stranded_retained_claude_card_starts_the_daemon_prepared_successor() {
    let source = stranded_claude(Some("6f1f6f1e-4a4b-4c4d-8e8f-909192939495"));
    let (result, resumed, asked) = resume_stranded(source.clone(), |source| {
        let mut successor = source.clone();
        successor.id = TerminalId::new();
        successor.proof = None;
        successor.native_continuity = Default::default();
        ServerMessage::Response {
            response: ServerResponse::ChatResumePrepared { session: successor },
        }
    });
    let Ok(ClientRequest::ChatStart {
        session,
        source: None,
        terminate_source: false,
        ..
    }) = result
    else {
        panic!("a proved successor must be started: {result:?}");
    };
    assert_eq!(asked, 2, "upgrade lineage, then resume preparation");
    assert_ne!(session.id, source.id);
    assert_eq!(session.launch, source.launch);
    assert!(session.proof.is_none());
    assert!(super::super::is_retained_resume_successor(
        &source, &session
    ));
    assert_eq!(resumed.as_ref(), Some(&source));
    // The daemon's start proves the successor; only that form commits.
    let mut started = session.clone();
    assert!(!super::super::is_retained_resume_commit(&source, &started));
    started.proof = Some(host_proof("current"));
    started.native_continuity = super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(super::super::is_retained_resume_commit(&source, &started));
    started.launch.recipe.arguments.push("--other".into());
    assert!(!super::super::is_retained_resume_commit(&source, &started));
}

#[test]
fn retained_resume_preparation_honors_typed_refusals() {
    for (retryable, expected) in [
        (true, super::super::Recovery::Retry),
        (false, super::super::Recovery::Blocked),
    ] {
        let (result, resumed, _) = resume_stranded(
            stranded_claude(Some("6f1f6f1e-4a4b-4c4d-8e8f-909192939495")),
            move |_| {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    "Exact preparation refusal",
                    retryable,
                ))
            },
        );
        let failure = result.unwrap_err();
        assert_eq!(failure.recovery, expected);
        assert!(failure.message.contains("Exact preparation refusal"));
        assert!(resumed.is_none());
    }
}

#[test]
fn stranded_retained_claude_card_never_replaces_a_live_or_unproved_owner() {
    let source = stranded_claude(Some("6f1f6f1e-4a4b-4c4d-8e8f-909192939495"));
    // A still-present owner is returned unchanged: attach, never replace.
    let (result, resumed, _) = resume_stranded(source.clone(), |source| ServerMessage::Response {
        response: ServerResponse::ChatResumePrepared {
            session: source.clone(),
        },
    });
    let failure = result.unwrap_err();
    assert_eq!(failure.recovery, crate::chat::Recovery::Retry);
    assert!(failure.message.contains("still holds this conversation"));
    assert!(
        failure.message.contains("close this pane"),
        "a refusal that retrying cannot clear names the way out"
    );
    assert!(resumed.is_none());
    // An unproved exit is refused by the daemon, and the reason is shown.
    let (result, resumed, _) = resume_stranded(source.clone(), |_| {
        ServerMessage::Error(ipc::ProtocolError::new(
            ipc::ProtocolErrorCode::TerminalUnavailable,
            "The old provider owner has no confirmed close receipt.",
            true,
        ))
    });
    let failure = result.unwrap_err();
    assert_eq!(failure.recovery, crate::chat::Recovery::Retry);
    assert!(failure.message.contains("no confirmed close receipt"));
    assert!(failure.message.contains("nothing was restarted or resent"));
    assert!(resumed.is_none());
    // A successor that changed the conversation is never started.
    let (result, resumed, _) = resume_stranded(source, |source| {
        let mut successor = source.clone();
        successor.id = TerminalId::new();
        successor.proof = None;
        successor.native_continuity = Default::default();
        successor.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        ServerMessage::Response {
            response: ServerResponse::ChatResumePrepared { session: successor },
        }
    });
    assert!(result.is_err());
    assert!(resumed.is_none());
}

#[test]
fn a_stranded_card_of_any_helper_resumes_its_exact_conversation() {
    for (provider, named) in retained_conversations() {
        let source = stranded(provider, Some(named));
        let (result, resumed, asked) = resume_stranded(source.clone(), |source| {
            let mut successor = source.clone();
            successor.id = TerminalId::new();
            successor.proof = None;
            successor.native_continuity = Default::default();
            ServerMessage::Response {
                response: ServerResponse::ChatResumePrepared { session: successor },
            }
        });
        let Ok(ClientRequest::ChatStart { session, .. }) = result else {
            panic!("the prepared {provider:?} successor must be started: {result:?}");
        };
        assert_eq!(asked, 2, "upgrade lineage, then resume preparation");
        assert_ne!(session.id, source.id);
        assert_eq!(session.launch, source.launch);
        assert_eq!(resumed, Some(source));
    }
}

#[test]
fn stranded_retained_card_without_a_conversation_id_asks_the_daemon() {
    // The daemon names what the ended actor confirmed, or proves it
    // confirmed nothing; the card starts that successor either way.
    for (provider, learned) in retained_conversations()
        .into_iter()
        .flat_map(|(provider, named)| [(provider, Some(named)), (provider, None)])
    {
        let source = stranded(provider, None);
        let (result, resumed, asked) = resume_stranded(source.clone(), move |source| {
            let mut successor = source.clone();
            successor.id = TerminalId::new();
            successor.proof = None;
            successor.native_continuity = Default::default();
            successor.launch.session_id = learned.map(str::to_owned);
            ServerMessage::Response {
                response: ServerResponse::ChatResumePrepared { session: successor },
            }
        });
        let Ok(ClientRequest::ChatStart { session, .. }) = result else {
            panic!("an unnamed card must start the daemon's successor");
        };
        assert_eq!(session.launch.session_id.as_deref(), learned);
        assert_eq!(resumed, Some(source));
        assert_eq!(asked, 2, "upgrade lineage, then resume preparation");
    }
    // A successor that changes anything but the learned conversation is
    // refused, as is one naming something that is not a conversation.
    for changed in [true, false] {
        let (result, resumed, _) = resume_stranded(stranded_claude(None), move |source| {
            let mut successor = source.clone();
            successor.id = TerminalId::new();
            successor.proof = None;
            successor.native_continuity = Default::default();
            if changed {
                successor.launch.recipe.arguments.push("--other".into());
            } else {
                successor.launch.session_id = Some("not-a-conversation".into());
            }
            ServerMessage::Response {
                response: ServerResponse::ChatResumePrepared { session: successor },
            }
        });
        assert!(result.is_err());
        assert!(resumed.is_none());
    }
    // Without a retirement that records the conversation, the daemon
    // refuses permanently for this card; Resume can locate a new descriptor.
    let (result, resumed, _) = resume_stranded(stranded_claude(None), |_| {
        ServerMessage::Error(ipc::ProtocolError::new(
            ipc::ProtocolErrorCode::TerminalUnavailable,
            "The saved Claude actor ended without a retirement that records which conversation it confirmed",
            false,
        ))
    });
    assert_eq!(result.unwrap_err().recovery, crate::chat::Recovery::Blocked);
    assert!(resumed.is_none());
}

#[test]
fn explicit_retry_classifies_exact_history_reader_and_live_successor() {
    for state in 0..8 {
        let proof = host_proof("current");
        let mut source = omp_card(Some(CONVERSATION), Some(proof.clone()));
        source.launch.provider = crate::agent::Provider::Claude;
        source.launch.recipe.program = "claude".into();
        source.launch.recipe.arguments.clear();
        let mut hosted = source.clone();
        if matches!(state, 1 | 7) {
            hosted.native_continuity =
                super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        } else if state == 2 || state == 4 {
            source.proof = Some(host_proof("previous"));
        }
        let origin = (state == 7).then(|| {
            source.proof = None;
            ipc::PaneResumeOrigin {
                registry: uuid::Uuid::new_v4(),
                card: crate::model::CardId::new(),
                source: source.clone(),
            }
        });
        let expected_origin = origin.clone();
        let expected = hosted.clone();
        let expected_source = source.clone();
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let server_proof = proof.clone();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            // The inventory alone shows state 2 its transcript, open already.
            for step in 0..if state == 2 { 1 } else { 2 } {
                let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
                let response = match (step, request.request) {
                    (0, ClientRequest::ChatList) => ServerResponse::ChatListed {
                        sessions: if !(3..5).contains(&state) {
                            vec![expected.clone()]
                        } else {
                            vec![]
                        },
                    },
                    (
                        1,
                        ClientRequest::ChatPreparePaneResume {
                            origin,
                            source,
                            with_queue: false,
                        },
                    ) if expected_origin.as_ref() == Some(origin.as_ref())
                        && source == expected =>
                    {
                        ServerResponse::ChatResumePrepared {
                            session: expected.clone(),
                        }
                    }
                    (1, ClientRequest::ChatPrepareResume { source })
                        if !(3..5).contains(&state) && state != 7 && source == expected =>
                    {
                        ServerResponse::ChatResumePrepared {
                            session: expected.clone(),
                        }
                    }
                    (1, ClientRequest::ResolveUpgradeChat { source })
                        if state >= 3 && source == expected_source =>
                    {
                        ServerResponse::UpgradeChatResolved {
                            session: expected.clone(),
                        }
                    }
                    other => panic!("unexpected explicit retry request: {other:?}"),
                };
                codec
                    .write(
                        &mut server,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: server_proof.clone(),
                            message: if step == 1 && matches!(state, 5 | 6) {
                                ServerMessage::Error(ipc::ProtocolError::new(
                                    ipc::ProtocolErrorCode::InvalidRequest,
                                    "Exact resume preparation refusal",
                                    state == 5,
                                ))
                            } else {
                                ServerMessage::Response { response }
                            },
                        },
                    )
                    .unwrap();
            }
        });
        let result = restore(
            &mut client,
            &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
            &mut 1,
            &proof,
            source,
            &mut None,
            &mut None,
            Intent::RetryStart,
            Capabilities::default(),
            origin.as_ref(),
            &|_| {},
        );
        worker.join().unwrap();
        match state {
            0 | 3 => assert!(
                matches!(result, Ok(ClientRequest::ChatStart { session, source: None, terminate_source: false, .. }) if session == hosted)
            ),
            // Read under an earlier daemon, a transcript opens again as such.
            1 | 2 | 4 | 7 => assert!(
                matches!(result, Ok(ClientRequest::ChatAttach { session }) if session == hosted)
            ),
            5 | 6 => {
                let failure = result.unwrap_err();
                assert_eq!(
                    failure.recovery,
                    if state == 5 {
                        crate::chat::Recovery::Retry
                    } else {
                        crate::chat::Recovery::Blocked
                    }
                );
                assert_eq!(failure.message, "Exact resume preparation refusal");
            }
            _ => unreachable!(),
        }
    }
}

fn negotiate_with_recovery(
    live: &HostSessionProof,
    session: Session,
    answer: ServerMessage,
) -> (
    Result<ClientRequest, StartFailure>,
    ClientRequest,
    Option<(Session, Session)>,
) {
    negotiate_with_restore_policy(live, session, answer, false)
}

fn negotiate_with_restore_policy(
    live: &HostSessionProof,
    session: Session,
    answer: ServerMessage,
    existing_only: bool,
) -> (
    Result<ClientRequest, StartFailure>,
    ClientRequest,
    Option<(Session, Session)>,
) {
    let intent = if existing_only {
        Intent::RestoreExisting
    } else {
        Intent::Restore
    };
    negotiate_with_restore_intent(live, session, answer, intent)
}

fn negotiate_with_restore_intent(
    live: &HostSessionProof,
    session: Session,
    answer: ServerMessage,
    intent: Intent,
) -> (
    Result<ClientRequest, StartFailure>,
    ClientRequest,
    Option<(Session, Session)>,
) {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let proof = live.clone();
    let parked_codex_retry = intent == Intent::RetryStart && is_parked_codex_retry_source(&session);
    let existing_only = intent == Intent::RestoreExisting || parked_codex_retry;
    let worker = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        if intent == Intent::RetryStart && !parked_codex_retry {
            let inventory: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert!(matches!(inventory.request, ClientRequest::ChatList));
            codec
                .write(
                    &mut server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id: Some(inventory.request_id),
                        proof: proof.clone(),
                        message: ServerMessage::Response {
                            response: ServerResponse::ChatListed { sessions: vec![] },
                        },
                    },
                )
                .unwrap();
        }
        let request = if existing_only {
            read_existing_only_request(&mut server)
        } else {
            codec.read(&mut server).unwrap().unwrap()
        };
        write_recovery_reply(&mut server, &request, &proof, answer, existing_only);
        request.request
    });
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut request_id = 2;
    let mut recovery = None;
    let outcome = restore(
        &mut client,
        &mut codec,
        &mut request_id,
        live,
        session,
        &mut recovery,
        &mut None,
        intent,
        Capabilities::only(ipc::named::ResolveExistingChat::CAPABILITY),
        None,
        &|_| {},
    );
    (outcome, worker.join().unwrap(), recovery)
}

/// Asks to join `saved`, which the daemon refuses for good, and answers the
/// look at its chats that follows with `hosted`.
fn join_refused_for_good(
    live: &HostSessionProof,
    saved: Session,
    hosted: Vec<Session>,
) -> (
    Result<ClientRequest, StartFailure>,
    Option<(Session, Session)>,
) {
    let (mut client, mut server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let proof = live.clone();
    let worker = thread::spawn(move || {
        let request = read_existing_only_request(&mut server);
        let refusal = ServerMessage::Error(ipc::ProtocolError::new(
            ipc::ProtocolErrorCode::InvalidRequest,
            "fixture: not the exact former conversation",
            false,
        ));
        write_recovery_reply(&mut server, &request, &proof, refusal, true);
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let inventory: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(inventory.request, ClientRequest::ChatList));
        let answer = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(inventory.request_id),
            proof,
            message: ServerMessage::Response {
                response: ServerResponse::ChatListed { sessions: hosted },
            },
        };
        codec.write(&mut server, &answer).unwrap();
        // Nothing else is asked, and least of all a start.
        let more: Option<ClientEnvelope> = codec.read(&mut server).ok().flatten();
        assert!(more.is_none());
    });
    let mut recovery = None;
    let outcome = restore(
        &mut client,
        &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
        &mut 2,
        live,
        saved,
        &mut recovery,
        &mut None,
        Intent::RestoreExisting,
        Capabilities::only(ipc::named::ResolveExistingChat::CAPABILITY),
        None,
        &|_| {},
    );
    drop(client);
    worker.join().unwrap();
    (outcome, recovery)
}

#[test]
fn a_chat_refused_for_good_is_joined_as_the_daemon_describes_it() {
    let live = host_proof("successor");
    let saved = omp_card(Some(CONVERSATION), Some(host_proof("former")));
    let mut hosted = saved.clone();
    hosted.proof = Some(live.clone());
    let (outcome, recovery) = join_refused_for_good(&live, saved.clone(), vec![hosted.clone()]);
    assert!(
        matches!(&outcome, Ok(ClientRequest::ChatAttach { session }) if *session == hosted),
        "{outcome:?}"
    );
    assert_eq!(recovery, Some((saved.clone(), hosted.clone())));

    let mut other = hosted.clone();
    other.id = TerminalId::new();
    let mut elsewhere = hosted.clone();
    elsewhere.launch.session_id = Some("another-conversation".into());
    for sessions in [vec![], vec![other], vec![elsewhere]] {
        let (outcome, recovery) = join_refused_for_good(&live, saved.clone(), sessions);
        let refusal = outcome.expect_err("another chat is not joined in its place");
        assert_eq!(refusal.recovery, super::super::Recovery::Blocked);
        assert_eq!(
            refusal.message,
            "fixture: not the exact former conversation"
        );
        assert_eq!(recovery, None);
    }
}

#[test]
fn a_missing_daemon_owned_chat_reopens_only_on_an_explicit_retry() {
    use ipc::ProtocolErrorCode::TerminalNotFound;
    let live = host_proof("successor");
    let saved = omp_card(Some(CONVERSATION), Some(host_proof("missing")));
    let missing = ipc::ProtocolError::new(TerminalNotFound, "Saved chat owner is gone", true);
    // The same established error outside Resolve still has the generic
    // retry behavior that older clients use.
    assert_eq!(
        start_failure(missing.clone()).recovery,
        super::super::Recovery::Retry
    );
    for intent in [Intent::RestoreExisting, Intent::Restore, Intent::RetryStart] {
        let (outcome, request, _) = negotiate_with_restore_intent(
            &live,
            saved.clone(),
            ServerMessage::Error(missing.clone()),
            intent,
        );
        assert!(matches!(
            request,
            ClientRequest::ResolveUpgradeChat { source } if source == saved
        ));
        if intent == Intent::RetryStart {
            let mut expected = saved.clone();
            expected.proof = Some(live.clone());
            assert!(matches!(
                outcome,
                Ok(ClientRequest::ChatStart {
                    session, source: None, terminate_source: false, ..
                }) if session == expected
            ));
        } else {
            assert_eq!(
                outcome.unwrap_err().recovery,
                super::super::Recovery::DaemonLost
            );
        }
    }
}

#[test]
fn recovery_restore_policy_leaves_explicit_provider_actions_unchanged() {
    use crate::instance::WindowRestorePolicy::{ExistingOnly, Ordinary};
    for intent in [Intent::Start, Intent::Resume, Intent::RetryStart] {
        assert_eq!(restore_intent(intent, ExistingOnly), intent);
        assert_eq!(restore_intent(intent, Ordinary), intent);
    }
    assert_eq!(
        restore_intent(Intent::Restore, ExistingOnly),
        Intent::RestoreExisting
    );
    assert_eq!(restore_intent(Intent::Restore, Ordinary), Intent::Restore);
}

#[test]
fn recovery_restore_does_not_autostart_a_missing_daemon() {
    const CHILD: &str = "CAGENTS_TEST_RECOVERY_ATTACH_WITHOUT_DAEMON";
    if std::env::var_os(CHILD).is_some() {
        crate::instance::initialize_window_restore_policy(
            crate::instance::WindowRestorePolicy::ExistingOnly,
        )
        .unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        assert!(!paths.lock.exists());
        // Eager background publishers and device/pane readers share this
        // entrypoint; they must not create a daemon admission either.
        let assert_socket_only = |result| match result {
            Err(crate::terminal::HostedTerminalStartError::HostProtocol(
                crate::control::ControlError::Connect(error),
            )) => assert!(matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )),
            other => panic!(
                "recovery must fail at the existing socket, before binary lookup or daemon admission: {other:?}"
            ),
        };
        assert_socket_only(crate::terminal::ensure_daemon_ready());
        assert!(!paths.lock.exists());
        assert_socket_only(crate::terminal::ensure_daemon_ready_for(
            crate::notifications::Application::Cagents,
        ));
        assert!(!paths.lock.exists());
        let result = ClientHandle::connect(
            crate::device::registry().primary(),
            stranded_claude(Some(CONVERSATION)),
            Intent::RestoreExisting,
            None,
            false,
            |_| {},
        );
        let failure = result.err().expect("missing daemon must refuse attachment");
        assert!(
            failure
                .message
                .starts_with("Cannot connect to the proven chat daemon:")
        );
        assert!(
            !paths.lock.exists(),
            "a read-only recovery attachment tried daemon admission"
        );
        assert!(!paths.socket.exists());
        crate::instance::finish_window_restore();
        assert_eq!(
            crate::instance::window_restore_policy(),
            crate::instance::WindowRestorePolicy::Ordinary
        );
        // The ordinary terminal/new-work path now reaches autostart's
        // executable lookup. This lib-test executable has no daemon
        // companion, so it refuses there without launching anything.
        assert!(matches!(
            crate::terminal::ensure_daemon_ready(),
            Err(crate::terminal::HostedTerminalStartError::HostBinaryMissing(_))
        ));
        // A queued initial attachment keeps its explicit intent even
        // when the worker does not run until after the startup verdict.
        let delayed = ClientHandle::connect(
            crate::device::registry().primary(),
            stranded_claude(Some(CONVERSATION)),
            Intent::RestoreExisting,
            None,
            false,
            |_| {},
        )
        .err()
        .unwrap();
        assert!(
            delayed
                .message
                .starts_with("Cannot connect to the proven chat daemon:")
        );
        let ordinary = ClientHandle::connect(
            crate::device::registry().primary(),
            stranded_claude(Some(CONVERSATION)),
            Intent::Restore,
            None,
            false,
            |_| {},
        )
        .err()
        .unwrap();
        assert!(
            !ordinary
                .message
                .starts_with("Cannot connect to the proven chat daemon:")
        );
        assert!(!paths.lock.exists());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for directory in ["home", "runtime", "config", "data", "cache"] {
        std::fs::create_dir(root.path().join(directory)).unwrap();
    }
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path().join("home"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env(CHILD, "1");
    // Keep hosted authority: the exact socket-only error below must prove
    // policy selection without relying on a separate lifecycle refusal.
    if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn recovery_restore_missing_claude_and_codex_never_prepare_or_start_a_provider() {
    for provider in [
        crate::agent::Provider::Claude,
        crate::agent::Provider::Codex,
    ] {
        for named in [false, true] {
            for proofless in [false, true] {
                let (stream, mut server) = UnixStream::pair().unwrap();
                let live = host_proof("recovery");
                let mut saved = if provider == crate::agent::Provider::Claude {
                    stranded_claude(named.then_some(CONVERSATION))
                } else {
                    let mut saved =
                        omp_card(named.then_some(CONVERSATION), Some(host_proof("old")));
                    saved.launch.provider = provider;
                    saved.launch.recipe.program = "codex".into();
                    saved
                };
                if proofless {
                    saved.proof = None;
                }
                let expected = saved.clone();
                let worker = thread::spawn(move || {
                    server
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    // A lasting refusal is checked once against what runs.
                    for step in 0..if proofless { 2 } else { 3 } {
                        let envelope = read_existing_only_request(&mut server);
                        let message = match (step, envelope.request.clone()) {
                            (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                                response: ServerResponse::Connected {
                                    proof: live.clone(),
                                    resumed: vec![],
                                },
                            },
                            (1, ClientRequest::ChatList) if proofless => ServerMessage::Response {
                                response: ServerResponse::ChatListed { sessions: vec![] },
                            },
                            (2, ClientRequest::ChatList) => ServerMessage::Response {
                                response: ServerResponse::ChatListed { sessions: vec![] },
                            },
                            (1, ClientRequest::ResolveUpgradeChat { source })
                                if !proofless && source == expected =>
                            {
                                ServerMessage::Error(ipc::ProtocolError::new(
                                    ipc::ProtocolErrorCode::TerminalUnavailable,
                                    "The exact retained holder is unavailable",
                                    false,
                                ))
                            }
                            other => {
                                panic!("recovery must not prepare or start a provider: {other:?}")
                            }
                        };
                        write_recovery_reply(&mut server, &envelope, &live, message, true);
                    }
                    let extra: Option<ClientEnvelope> = ipc::read_frame(&mut server).unwrap();
                    assert!(
                        extra.is_none(),
                        "a missing recovery attachment sent an extra provider request"
                    );
                });
                let result = ClientHandle::connect_on(
                    crate::device::registry().primary(),
                    stream,
                    saved,
                    Intent::RestoreExisting,
                    None,
                    false,
                    None,
                    None,
                    |_| {},
                );
                let failure = result.err().expect("missing exact lineage must refuse");
                assert_eq!(
                    failure.recovery,
                    if proofless {
                        super::super::Recovery::Retry
                    } else {
                        super::super::Recovery::Blocked
                    }
                );
                assert!(failure.message.contains(if proofless {
                    "nothing was started"
                } else {
                    "The exact retained holder is unavailable"
                }));
                worker.join().unwrap();
            }
        }
    }
}

#[test]
fn recovery_restore_preserves_typed_refusals_without_provider_requests() {
    for (code, retryable, recovery) in [
        (
            ipc::ProtocolErrorCode::TerminalUnavailable,
            false,
            super::super::Recovery::Blocked,
        ),
        (
            ipc::ProtocolErrorCode::TerminalUnavailable,
            true,
            super::super::Recovery::Retry,
        ),
        (
            ipc::ProtocolErrorCode::AccountRemoved,
            false,
            super::super::Recovery::Account(None),
        ),
        (
            ipc::ProtocolErrorCode::ChatCapacity,
            false,
            super::super::Recovery::Capacity,
        ),
    ] {
        let source = stranded_claude(Some(CONVERSATION));
        let expected = source.clone();
        let live = host_proof("recovery");
        let (stream, mut server) = UnixStream::pair().unwrap();
        // A lasting refusal is checked once against what runs.
        let blocked = recovery == super::super::Recovery::Blocked;
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for step in 0..if blocked { 3 } else { 2 } {
                let envelope = read_existing_only_request(&mut server);
                let message = match (step, envelope.request.clone()) {
                    (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: live.clone(),
                            resumed: vec![],
                        },
                    },
                    (1, ClientRequest::ResolveUpgradeChat { source }) if source == expected => {
                        ServerMessage::Error(ipc::ProtocolError::new(
                            code,
                            "Exact saved source refusal",
                            retryable,
                        ))
                    }
                    (2, ClientRequest::ChatList) => ServerMessage::Response {
                        response: ServerResponse::ChatListed { sessions: vec![] },
                    },
                    other => {
                        panic!("read-only restore must not prepare or start a provider: {other:?}")
                    }
                };
                write_recovery_reply(&mut server, &envelope, &live, message, true);
            }
            let extra: Option<ClientEnvelope> = ipc::read_frame(&mut server).unwrap();
            assert!(
                extra.is_none(),
                "typed refusal must not trigger Attach, PrepareResume, or Start"
            );
        });
        let failure = ClientHandle::connect_on(
            crate::device::registry().primary(),
            stream,
            source,
            Intent::RestoreExisting,
            None,
            false,
            None,
            None,
            |_| {},
        )
        .err()
        .expect("daemon refused attachment");
        assert_eq!(failure.recovery, recovery);
        assert_eq!(failure.message, "Exact saved source refusal");
        worker.join().unwrap();
    }
}

/// A recovery pane only attaches, so a refused attachment it could act
/// on becomes Retry. A permanent refusal, including one a restart lifts,
/// keeps its kind and the daemon's exact words.
#[test]
fn recovery_restore_keeps_permanent_attach_refusals_as_they_are() {
    use super::super::Recovery;
    for (code, message, retryable, recovery) in [
        (
            ipc::ProtocolErrorCode::TerminalUnavailable,
            "Exact attachment refusal",
            false,
            Recovery::Blocked,
        ),
        (
            ipc::ProtocolErrorCode::UnprovenChatOwner,
            "An earlier process may still run.",
            false,
            Recovery::RecheckOwner,
        ),
        (
            ipc::ProtocolErrorCode::UntraceableChatOwner,
            "An earlier process may still run.",
            false,
            Recovery::AfterRestart,
        ),
        (
            ipc::ProtocolErrorCode::AccountRemoved,
            "Exact attachment refusal",
            false,
            Recovery::Retry,
        ),
    ] {
        let live = host_proof("recovery");
        let saved = stranded_claude(Some(CONVERSATION));
        let mut current = saved.clone();
        current.proof = Some(live.clone());
        let expected = saved.clone();
        let (stream, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            for step in 0..3 {
                let envelope = read_existing_only_request(&mut server);
                let reply = match (step, envelope.request.clone()) {
                    (0, ClientRequest::Connect { .. }) => ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: live.clone(),
                            resumed: vec![],
                        },
                    },
                    (1, ClientRequest::ResolveUpgradeChat { source }) if source == expected => {
                        ServerMessage::Response {
                            response: ServerResponse::UpgradeChatResolved {
                                session: current.clone(),
                            },
                        }
                    }
                    (2, ClientRequest::ChatAttach { session }) if session == current => {
                        ServerMessage::Error(ipc::ProtocolError::new(code, message, retryable))
                    }
                    other => panic!("read-only restore must only attach: {other:?}"),
                };
                write_recovery_reply(&mut server, &envelope, &live, reply, true);
            }
            let extra: Option<ClientEnvelope> = ipc::read_frame(&mut server).unwrap();
            assert!(extra.is_none(), "a refused attachment starts nothing");
        });
        let failure = ClientHandle::connect_on(
            crate::device::registry().primary(),
            stream,
            saved,
            Intent::RestoreExisting,
            None,
            false,
            None,
            None,
            |_| {},
        )
        .err()
        .expect("daemon refused attachment");
        worker.join().unwrap();
        assert_eq!(failure.recovery, recovery, "{code:?}");
        if recovery == Recovery::Retry {
            assert!(failure.message.starts_with(message), "{}", failure.message);
            assert!(
                failure.message.contains("only attaches"),
                "{}",
                failure.message
            );
        } else {
            assert_eq!(failure.message, message, "{code:?}");
        }
    }
}

#[test]
fn recovery_restore_keeps_exact_live_and_issued_history_attachments() {
    let live = host_proof("recovery");
    let retained = stranded_claude(Some("6f1f6f1e-4a4b-4c4d-8e8f-909192939495"));
    for history in [false, true] {
        let mut saved = retained.clone();
        if history {
            saved.native_continuity = super::super::NativeContinuity::ReconnectOnly;
        }
        let mut current = saved.clone();
        current.proof = Some(live.clone());
        let (outcome, asked, _) = negotiate_with_restore_policy(
            &live,
            saved.clone(),
            ServerMessage::Response {
                response: ServerResponse::UpgradeChatResolved {
                    session: current.clone(),
                },
            },
            true,
        );
        assert!(matches!(asked, ClientRequest::ResolveUpgradeChat { source } if source == saved));
        assert!(matches!(outcome, Ok(ClientRequest::ChatAttach { session }) if session == current));
    }
    let mut same_owner = retained;
    same_owner.proof = Some(live.clone());
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let request = restore(
        &mut client,
        &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
        &mut 2,
        &live,
        same_owner.clone(),
        &mut None,
        &mut None,
        Intent::RestoreExisting,
        Capabilities::only(ipc::named::ResolveExistingChat::CAPABILITY),
        None,
        &|_| {},
    )
    .unwrap();
    assert!(matches!(request, ClientRequest::ChatAttach { session } if session == same_owner));
    drop(client);
    assert!(
        ipc::read_frame::<ClientEnvelope>(&mut server)
            .unwrap()
            .is_none()
    );
}

#[test]
fn existing_only_restore_does_not_use_restart_capable_lookup_on_an_older_daemon() {
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let live = host_proof("live");
    let mut saved = omp_card(Some(CONVERSATION), Some(host_proof("previous")));
    saved.launch.provider = crate::agent::Provider::Codex;
    saved.launch.recipe.program = "codex".into();
    let peer = thread::spawn(move || {
        let request: ClientEnvelope = ipc::read_frame(&mut server).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
        write_recovery_reply(
            &mut server,
            &request,
            &live,
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: live.clone(),
                    resumed: vec![],
                },
            },
            false,
        );
        assert!(
            ipc::read_frame::<ClientEnvelope>(&mut server)
                .unwrap()
                .is_none()
        );
    });
    let failure = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        saved,
        Intent::RestoreExisting,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .err()
    .unwrap();
    assert_eq!(failure.recovery, crate::chat::Recovery::Retry);
    assert!(failure.message.contains("Update this device's daemon"));
    peer.join().unwrap();
}

#[test]
fn ordinary_restore_stops_if_sending_the_upgrade_lookup_fails() {
    let (mut client, _server) = UnixStream::pair().unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let saved = omp_card(Some(CONVERSATION), Some(host_proof("previous")));
    let result = restore(
        &mut client,
        &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
        &mut 2,
        &host_proof("current"),
        saved,
        &mut None,
        &mut None,
        Intent::Restore,
        Capabilities::default(),
        None,
        &|_| {},
    );
    assert!(
        result.is_err(),
        "a failed lookup write cannot lead to a provider start"
    );
}

#[test]
fn a_changed_midstream_proof_retries_a_new_handshake_instead_of_binding() {
    let expected = host_proof("expected");
    let foreign = host_proof("foreign");
    let (mut client, mut server) = UnixStream::pair().unwrap();
    FrameCodec::new(ipc::MAX_FRAME_BYTES)
        .write(
            &mut server,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(2),
                proof: foreign,
                message: ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::ProofMismatch,
                    "The former connection changed its daemon proof",
                    false,
                )),
            },
        )
        .unwrap();
    let failure = receive_start(
        &mut client,
        &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
        2,
        Some(&expected),
    )
    .unwrap_err();
    assert_eq!(failure.recovery, crate::chat::Recovery::Retry);
    assert!(failure.message.contains("former connection"));
}

#[test]
fn initial_hard_target_rejects_a_foreign_proof_response_without_attaching() {
    let expected = host_proof("expected");
    let foreign = host_proof("foreign");
    let (mut client, mut server) = UnixStream::pair().unwrap();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: foreign.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: foreign,
                            resumed: vec![],
                        },
                    },
                },
            )
            .unwrap();
        assert!(
            codec.read::<ClientEnvelope>(&mut server).unwrap().is_none(),
            "a mismatched response cannot lead to an Attach or Start"
        );
    });
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    codec
        .write(
            &mut client,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: 1,
                proof: None,
                request: ClientRequest::Connect {
                    expected_host: Some(expected.clone()),
                    resume: vec![],
                },
            },
        )
        .unwrap();
    let failure = receive_connect(&mut client, &mut codec, 1, Some(&expected)).unwrap_err();
    assert_eq!(failure.recovery, crate::chat::Recovery::Blocked);
    drop(client);
    worker.join().unwrap();
}

#[test]
fn cold_retained_codex_resolve_refusal_keeps_the_daemons_recovery() {
    let live = host_proof("current");
    for retryable in [false, true] {
        let mut source = omp_card(Some(CONVERSATION), Some(host_proof("previous")));
        source.launch.provider = crate::agent::Provider::Codex;
        source.launch.recipe.program = "codex".into();
        source.native_continuity = super::super::NativeContinuity::Durable {
            provider_version: "0.100.0".into(),
        };
        let (result, request, recovery) = negotiate_with_recovery(
            &live,
            source.clone(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::InvalidRequest,
                "Exact retained source refusal",
                retryable,
            )),
        );
        assert!(
            matches!(request, ClientRequest::ResolveUpgradeChat { source: requested } if requested == source)
        );
        let failure = result.unwrap_err();
        assert_eq!(
            failure.recovery,
            if retryable {
                crate::chat::Recovery::Retry
            } else {
                crate::chat::Recovery::Blocked
            }
        );
        assert!(failure.message.contains("Exact retained source refusal"));
        assert!(recovery.is_none());
    }
}

#[test]
fn parked_codex_retry_prepares_the_exact_saved_pane_or_managed_chat() {
    for scoped in [false, true] {
        let source = durable_owned_codex_card();
        let live = host_proof("current");
        let mut reopened = source.clone();
        reopened.proof = Some(live.clone());
        let origin = scoped.then(|| ipc::PaneResumeOrigin {
            registry: uuid::Uuid::new_v4(),
            card: crate::model::CardId::new(),
            source: source.clone(),
        });
        let expected = source.clone();
        let prepared = reopened.clone();
        let requested_origin = origin.clone();
        let proof = live.clone();
        let (stream, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let lookup = read_existing_only_request(&mut server);
            assert_eq!(lookup.proof.as_ref(), Some(&proof));
            assert_eq!(
                lookup.request,
                ClientRequest::ResolveUpgradeChat {
                    source: expected.clone()
                }
            );
            write_recovery_reply(
                &mut server,
                &lookup,
                &proof,
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalNotFound,
                    "The conversation is paused",
                    true,
                )),
                true,
            );
            let prepare: ClientEnvelope = ipc::read_frame(&mut server).unwrap().unwrap();
            assert_eq!(prepare.proof.as_ref(), Some(&proof));
            match (requested_origin, &prepare.request) {
                (
                    Some(expected_origin),
                    ClientRequest::ChatPreparePaneResume {
                        origin,
                        source,
                        with_queue: false,
                    },
                ) => {
                    assert_eq!(origin.as_ref(), &expected_origin);
                    assert_eq!(source, &expected);
                }
                (None, ClientRequest::ChatPrepareResume { source }) => {
                    assert_eq!(source, &expected)
                }
                (_, other) => panic!("expected exact Codex resume preparation, got {other:?}"),
            }
            write_recovery_reply(
                &mut server,
                &prepare,
                &proof,
                ServerMessage::Response {
                    response: ServerResponse::ChatResumePrepared {
                        session: prepared.clone(),
                    },
                },
                false,
            );
            let attach: ClientEnvelope = ipc::read_frame(&mut server).unwrap().unwrap();
            assert_eq!(attach.proof.as_ref(), Some(&proof));
            assert_eq!(
                attach.request,
                ClientRequest::ChatAttach {
                    session: prepared.clone()
                }
            );
            write_recovery_reply(
                &mut server,
                &attach,
                &proof,
                ServerMessage::Response {
                    response: ServerResponse::ChatAttached {
                        session: prepared,
                        snapshot: Snapshot {
                            session_id: Some(CONVERSATION.into()),
                            ready: true,
                            ..Snapshot::default()
                        },
                    },
                },
                false,
            );
        });
        let handle = ClientHandle::connect_on_with_pane(
            crate::device::registry().primary(),
            ChatStream::Proven {
                stream,
                run: live.into(),
                protocol: PROTOCOL_VERSION,
                capabilities: Capabilities::only(ipc::named::ResolveExistingChat::CAPABILITY),
            },
            source.clone(),
            Intent::RetryStart,
            None,
            false,
            None,
            None,
            origin.map(PaneConnection::Resume),
            |_| {},
        )
        .unwrap();
        let recovery = handle.authenticated_upgrade_recovery().unwrap();
        assert!(recovery.validate());
        assert_eq!(recovery.source(), &source);
        assert_eq!(recovery.replacement(), &reopened);
        worker.join().unwrap();
    }
}

#[test]
fn parked_codex_restore_existing_and_older_retry_never_prepare() {
    for (intent, code, recovery) in [
        (
            Intent::RestoreExisting,
            ipc::ProtocolErrorCode::TerminalNotFound,
            super::super::Recovery::DaemonLost,
        ),
        (
            Intent::RetryStart,
            ipc::ProtocolErrorCode::TerminalUnavailable,
            super::super::Recovery::Retry,
        ),
    ] {
        let source = durable_owned_codex_card();
        let expected = source.clone();
        let live = host_proof("current");
        let proof = live.clone();
        let (stream, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let lookup = read_existing_only_request(&mut server);
            assert_eq!(lookup.proof.as_ref(), Some(&proof));
            assert_eq!(
                lookup.request,
                ClientRequest::ResolveUpgradeChat { source: expected }
            );
            write_recovery_reply(
                &mut server,
                &lookup,
                &proof,
                ServerMessage::Error(ipc::ProtocolError::new(code, "Exact Codex lookup", true)),
                true,
            );
            assert!(
                ipc::read_frame::<ClientEnvelope>(&mut server)
                    .unwrap()
                    .is_none()
            );
        });
        let failure = ClientHandle::connect_on(
            crate::device::registry().primary(),
            ChatStream::Proven {
                stream,
                run: live.into(),
                protocol: PROTOCOL_VERSION,
                capabilities: Capabilities::only(ipc::named::ResolveExistingChat::CAPABILITY),
            },
            source,
            intent,
            None,
            false,
            None,
            None,
            |_| {},
        )
        .err()
        .expect("the daemon did not authorize preparation");
        assert_eq!(failure.recovery, recovery);
        assert_eq!(failure.message, "Exact Codex lookup");
        worker.join().unwrap();
    }
}

#[test]
fn parked_codex_retry_reattaches_only_the_exact_reopened_conversation() {
    let source = durable_owned_codex_card();
    let proof = host_proof("current");
    let mut reopened = source.clone();
    reopened.proof = Some(proof.clone());
    for changed in [false, true] {
        let mut answer = reopened.clone();
        if changed {
            answer.launch.session_id = Some("other-thread".into());
        }
        let (result, request, recovery) = negotiate_with_restore_intent(
            &proof,
            source.clone(),
            ServerMessage::Response {
                response: ServerResponse::UpgradeChatResolved { session: answer },
            },
            Intent::RetryStart,
        );
        assert!(
            matches!(request, ClientRequest::ResolveUpgradeChat { source: asked } if asked == source)
        );
        if changed {
            assert!(result.is_err());
            assert!(recovery.is_none());
        } else {
            assert!(
                matches!(result, Ok(ClientRequest::ChatAttach { session }) if session == reopened)
            );
            assert_eq!(recovery, Some((source.clone(), reopened.clone())));
        }
    }
}

#[test]
fn same_thread_codex_resume_normalization_requires_explicit_rebind() {
    let live = host_proof("live");
    let source = durable_owned_codex_card();
    let mut replacement = source.clone();
    replacement.proof = Some(live.clone());
    replacement
        .launch
        .recipe
        .arguments
        .splice(0..0, ["resume".into(), CONVERSATION.into()]);
    let (outcome, _, recovery) = negotiate_with_recovery(
        &live,
        source.clone(),
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved {
                session: replacement.clone(),
            },
        },
    );
    assert!(matches!(outcome, Ok(ClientRequest::ChatAttach { session }) if session == replacement));
    assert_eq!(recovery, Some((source.clone(), replacement.clone())));
    for alteration in 0..5 {
        let mut invalid = replacement.clone();
        match alteration {
            0 => invalid.launch.recipe.arguments[1] = "other-thread".into(),
            1 => invalid.launch.recipe.arguments.push("--different".into()),
            2 => {
                invalid
                    .launch
                    .recipe
                    .environment
                    .insert("ACCOUNT_HOME".into(), "/other".into());
            }
            3 => invalid.launch.recipe.program = "other-provider".into(),
            _ => invalid.owned_codex_listener = None,
        }
        let (outcome, _, recovery) = negotiate_with_recovery(
            &live,
            source.clone(),
            ServerMessage::Response {
                response: ServerResponse::UpgradeChatResolved { session: invalid },
            },
        );
        assert!(outcome.is_err(), "alteration {alteration}");
        assert!(recovery.is_none());
    }
}

#[test]
fn authenticated_upgrade_rotation_preserves_provenance_and_known_thread_identity() {
    let live = host_proof("live");
    for previous in [None, Some(CONVERSATION), Some("previous-conversation")] {
        let source = omp_card(previous, Some(host_proof("previous")));
        let mut resolved = source.clone();
        resolved.proof = Some(live.clone());
        resolved.launch.session_id = Some(CONVERSATION.into());
        let (outcome, _, recovery) = negotiate_with_recovery(
            &live,
            source.clone(),
            ServerMessage::Response {
                response: ServerResponse::UpgradeChatResolved {
                    session: resolved.clone(),
                },
            },
        );
        if previous.is_some_and(|id| id != CONVERSATION) {
            assert!(outcome.is_err(), "a known provider thread cannot rotate");
            assert!(recovery.is_none());
        } else {
            assert!(
                matches!(outcome, Ok(ClientRequest::ChatAttach { session }) if session == resolved)
            );
            assert_eq!(recovery, Some((source, resolved)));
        }
    }
    let source = omp_card(Some(CONVERSATION), Some(host_proof("previous")));
    let mut resolved = source.clone();
    resolved.proof = Some(live.clone());
    resolved.launch.session_id = Some(CONVERSATION.into());
    resolved
        .launch
        .recipe
        .environment
        .insert("ACCOUNT_HOME".into(), "/different".into());
    let (outcome, _, recovery) = negotiate_with_recovery(
        &live,
        source,
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved { session: resolved },
        },
    );
    assert!(outcome.is_err());
    assert!(recovery.is_none());
}

/// An application update replaces the executables and restarts the daemon,
/// so every saved chat proof is stale afterwards and the daemon holds no
/// upgrade checkpoint for a restart it did not perform itself. A card that
/// treated that as an exact-attach failure never started the provider that
/// would have read its conversation back.
#[test]
fn a_restarted_daemon_still_resumes_the_conversation_a_card_was_showing() {
    let live = host_proof("live");
    let stale = host_proof("before-the-update");

    // The hosting daemon is still the live one, so its writer is there to
    // attach to and nothing needs to be asked first.
    let (mut client, _server) = UnixStream::pair().unwrap();
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut request_id = 2;
    let attach = restore(
        &mut client,
        &mut codec,
        &mut request_id,
        &live,
        omp_card(Some(CONVERSATION), Some(live.clone())),
        &mut None,
        &mut None,
        Intent::Restore,
        Capabilities::default(),
        None,
        &|_| {},
    )
    .expect("a live proof attaches");
    assert!(matches!(attach, ClientRequest::ChatAttach { .. }));
    assert_eq!(request_id, 2, "an attach asks the daemon nothing first");

    // The saved proof is stale and the restart left no lineage, which is
    // every card after an installer-driven update.
    let (outcome, asked) = negotiate(
        &live,
        omp_card(Some(CONVERSATION), Some(stale.clone())),
        ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
            "No durable upgrade replacement exists for this native chat",
            false,
        )),
    );
    assert!(
        matches!(asked, ClientRequest::ResolveUpgradeChat { .. }),
        "a stale proof asks the daemon for its upgrade lineage before giving up on attaching"
    );
    let ClientRequest::ChatStart {
        session,
        source,
        terminate_source,
        ..
    } = outcome.expect("a refused lineage resumes rather than failing")
    else {
        panic!("a card with a saved conversation must start the provider on it");
    };
    assert_eq!(
        session.launch.session_id.as_deref(),
        Some(CONVERSATION),
        "the exact saved conversation is what the provider is started on"
    );
    assert_eq!(
        session.proof.as_ref(),
        Some(&live),
        "the start carries the proof the live daemon just gave, not the saved one"
    );
    assert!(source.is_none() && !terminate_source);

    // A conversation converted from a terminal resumes the same way, but
    // must carry no client-chosen execution environment: the daemon
    // refuses one outright for any chat that still names a source
    // terminal, and a refused start is a card that does not come back.
    let mut converted = omp_card(Some(CONVERSATION), Some(stale));
    converted.terminal = Some(Box::new(crate::model::TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: converted.id,
        launch: converted.launch.recipe.clone(),
        continuity: crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: converted.launch.recipe.clone(),
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
    }));
    let (outcome, _) = negotiate(
        &live,
        converted,
        ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
            "No durable upgrade replacement exists for this native chat",
            false,
        )),
    );
    let ClientRequest::ChatStart {
        execution_environment,
        ..
    } = outcome.expect("a terminal-derived card resumes too")
    else {
        panic!("a card with a saved conversation must start the provider on it");
    };
    assert!(
        execution_environment.0.is_empty(),
        "a chat naming a source terminal takes the daemon's environment, never a client's"
    );
}

/// #9751: a chat that took over an ended terminal clears `session.terminal`
/// when placed, yet must still withhold this window's environment rather than
/// sending the window's provider credentials over the daemon's.
#[test]
fn restore_with_withheld_window_environment_sends_empty_execution_environment() {
    let live = host_proof("live");
    let stale = host_proof("before-the-update");
    let card = omp_card(Some(CONVERSATION), Some(stale));
    assert!(card.terminal.is_none());

    let (mut client, mut server) = UnixStream::pair().unwrap();
    let live_reply = live.clone();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::ResolveUpgradeChat { .. }
        ));
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: live_reply,
                    message: ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
                        crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
                        "No durable upgrade replacement exists for this native chat",
                        false,
                    )),
                },
            )
            .unwrap();
    });
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    let mut request_id = 2;
    let outcome = restore_with_environment(
        &mut client,
        &mut codec,
        &mut request_id,
        &live,
        card.clone(),
        &mut None,
        &mut None,
        Intent::Restore,
        Capabilities::default(),
        None,
        &|_| {},
        false,
    );
    peer.join().unwrap();
    let ClientRequest::ChatStart {
        execution_environment,
        ..
    } = outcome.expect("terminal-originated card resumes without window overrides")
    else {
        panic!("expected ChatStart");
    };
    assert!(
        execution_environment.0.is_empty(),
        "withholding window environment must send an empty execution environment"
    );
    assert!(
        native_environment(&card, false, Capabilities::default())
            .0
            .is_empty()
    );
}

/// A daemon that did upgrade itself can still map the saved descriptor onto
/// the conversation it restarted under, and that attachment wins over
/// starting a second provider on the same conversation.
#[test]
fn a_proven_upgrade_lineage_attaches_instead_of_starting_a_second_provider() {
    let live = host_proof("live");
    let saved = omp_card(Some(CONVERSATION), Some(host_proof("before-the-upgrade")));
    let mut restored = saved.clone();
    restored.proof = Some(live.clone());
    let (outcome, _) = negotiate(
        &live,
        saved.clone(),
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved {
                session: restored.clone(),
            },
        },
    );
    let ClientRequest::ChatAttach { session } = outcome.expect("a proven lineage attaches") else {
        panic!("a proven lineage must attach");
    };
    assert_eq!(session, restored);

    let mut wrong_thread = restored.clone();
    wrong_thread.launch.session_id = Some("different-known-thread".into());
    let (outcome, _) = negotiate(
        &live,
        saved.clone(),
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved {
                session: wrong_thread,
            },
        },
    );
    assert!(
        outcome.is_err(),
        "a confirmed replacement cannot change a saved known thread"
    );

    // A replacement for a different chat proves nothing about this one.
    // A known conversation identifier remains part of its exact source.
    let mut other = restored.clone();
    other.id = TerminalId::new();
    let (outcome, _) = negotiate(
        &live,
        saved,
        ServerMessage::Response {
            response: ServerResponse::UpgradeChatResolved { session: other },
        },
    );
    assert!(
        matches!(outcome, Ok(ClientRequest::ChatStart { .. })),
        "a mismatched lineage falls back to resuming, never to attaching"
    );
}

/// A conversation that cannot be resumed and cannot be named is the one
/// case where retrying is not a real answer, so the card is told to offer
/// the only thing left instead of being handed a retry that cannot work.
#[test]
fn a_card_with_nothing_to_resume_asks_for_a_new_conversation_in_the_daemons_words() {
    let live = host_proof("live");
    let (outcome, _) = negotiate(
        &live,
        omp_card(None, Some(host_proof("before-the-update"))),
        ServerMessage::Error(crate::terminal_ipc::ProtocolError::new(
            crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
            "No durable upgrade replacement exists for this native chat",
            false,
        )),
    );
    let failure = outcome.expect_err("nothing can be resumed here");
    assert_eq!(failure.recovery, crate::chat::Recovery::Fresh);
    assert!(
        failure
            .message
            .contains("No durable upgrade replacement exists for this native chat"),
        "the daemon's own refusal has to reach the card: {}",
        failure.message
    );
}

/// Drives a whole restore against a daemon that has just restarted: it
/// proves a new identity, holds no upgrade checkpoint for a restart it did
/// not perform, and then answers the resume with `answer`.
fn restore_against(
    session: Session,
    answer: impl FnOnce(ClientRequest) -> ServerMessage + Send + 'static,
) -> Result<ClientHandle, StartFailure> {
    restore_with_lineage(session, None, answer)
}

/// A chat attached to a daemon that answers no read, and what that is told.
fn attached_and_watched() -> (ClientHandle, std::sync::mpsc::Receiver<ClientRequest>) {
    let session = omp_card(Some(CONVERSATION), Some(host_proof("before-the-update")));
    let resolved = Session {
        proof: Some(host_proof("live")),
        ..session.clone()
    };
    let (seen, requests) = std::sync::mpsc::channel();
    let handle = super::fixture::restore_watched(session, resolved, seen, |request| {
        let ClientRequest::ChatAttach { session } = request else {
            panic!("a live conversation is attached: {request:?}");
        };
        let snapshot = Snapshot {
            session_id: session.launch.session_id.clone(),
            ready: true,
            ..Default::default()
        };
        ServerMessage::Response {
            response: ServerResponse::ChatAttached { session, snapshot },
        }
    })
    .unwrap();
    (handle, requests)
}

/// It holds what it was attached with, and what came since nobody told it.
#[test]
fn a_chat_attached_out_of_sight_is_behind_once_it_is_shown() {
    let (handle, _requests) = attached_and_watched();
    assert!(!handle.is_behind());
    handle.set_interest(false, true).unwrap();
    handle.set_interest(true, true).unwrap();
    assert!(handle.is_behind());
    handle.deliver_unchanged_for_test();
    assert!(!handle.is_behind());
}

/// The daemon hears of each message the person writes, also while the window
/// holds an earlier one, and of nothing where the window's state is the same.
#[test]
fn a_message_held_behind_another_is_told_to_the_daemon() {
    let (handle, requests) = attached_and_watched();
    let next = || loop {
        match requests.recv_timeout(Duration::from_secs(5)).unwrap() {
            ClientRequest::ChatHoldsFollowups { held, .. } => break held,
            ClientRequest::ChatVisibility { .. } => {}
            request => panic!("{request:?}"),
        }
    };
    handle.set_holds_followups(true).unwrap();
    assert!(next());
    handle.set_holds_followups(true).unwrap();
    handle.note_written().unwrap();
    assert!(next(), "the second message");
    handle.set_holds_followups(false).unwrap();
    assert!(!next(), "nothing in between");
}

#[test]
fn exact_existing_attachment_sends_nothing_past_a_mismatched_daemon_handshake() {
    let published = host_proof("published");
    let session = omp_card(Some(CONVERSATION), Some(published.clone()));
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let hello = codec.read::<ClientEnvelope>(&mut server).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect {
            expected_host: Some(expected), ..
        } if expected == published));
        let proof = host_proof("later");
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
        assert!(codec.read::<ClientEnvelope>(&mut server).unwrap().is_none());
    });
    let result = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::RestoreExisting,
        None,
        false,
        None,
        Some(AttachmentTarget::Exact),
        |_| {},
    );
    assert!(result.is_err());
    peer.join().unwrap();
}

#[test]
fn canonical_upgrade_requires_exact_lineage_before_attach_and_never_starts() {
    // 0: exact success; 1: no lineage; 2: different resolved descriptor;
    // 3: changed live daemon; 4: changed attached descriptor;
    // 5: unconfirmed snapshot; 6: invalid canonical source transition;
    // 7: an unnamed source learns its authenticated identity.
    for case in 0..8 {
        let source = omp_card(
            (case != 7).then_some(CONVERSATION),
            Some(host_proof("prior")),
        );
        let mut expected = source.clone();
        expected.proof = Some(host_proof("live"));
        expected.launch.session_id = Some(CONVERSATION.into());
        if case == 6 {
            expected.launch.recipe.program = "another-program".into();
        }
        let mut live = host_proof("live");
        if case == 3 {
            live = host_proof("unexpected-live");
        }
        let (client, mut server) = UnixStream::pair().unwrap();
        // XNU can reject socket options once the client closes. Arm the
        // fixture's deadlines while both ends are still open.
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let original = source.clone();
        let canonical = expected.clone();
        let worker = thread::spawn(move || {
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let mut requests = Vec::new();
            while let Some(request) = codec.read::<ClientEnvelope>(&mut server).unwrap() {
                let finished = matches!(&request.request, ClientRequest::ChatAttach { .. });
                let response = match &request.request {
                    ClientRequest::Connect { expected_host, .. } => {
                        assert_eq!(expected_host, &canonical.proof);
                        ServerMessage::Response {
                            response: ServerResponse::Connected {
                                proof: live.clone(),
                                resumed: Vec::new(),
                            },
                        }
                    }
                    ClientRequest::ResolveUpgradeChat { source } => {
                        assert_eq!(source, &original);
                        assert_eq!(request.proof.as_ref(), Some(&live));
                        if case == 1 {
                            ServerMessage::Error(ipc::ProtocolError::new(
                                ipc::ProtocolErrorCode::TerminalUnavailable,
                                "No authenticated upgrade lineage",
                                false,
                            ))
                        } else {
                            let mut resolved = canonical.clone();
                            if case == 2 {
                                resolved.launch.recipe.arguments.push("--changed".into());
                            }
                            ServerMessage::Response {
                                response: ServerResponse::UpgradeChatResolved { session: resolved },
                            }
                        }
                    }
                    ClientRequest::ChatAttach { session } => {
                        assert_eq!(session, &canonical);
                        assert_eq!(request.proof.as_ref(), Some(&live));
                        let mut session = session.clone();
                        if case == 4 {
                            session.launch.recipe.arguments.push("--changed".into());
                        }
                        ServerMessage::Response {
                            response: ServerResponse::ChatAttached {
                                session,
                                snapshot: Snapshot {
                                    session_id: Some(
                                        if case == 5 {
                                            "other-thread"
                                        } else {
                                            CONVERSATION
                                        }
                                        .into(),
                                    ),
                                    ready: true,
                                    ..Default::default()
                                },
                            },
                        }
                    }
                    other => panic!("strict upgrade must never issue {other:?}"),
                };
                requests.push(request.request);
                codec
                    .write(
                        &mut server,
                        &ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: live.clone(),
                            message: response,
                        },
                    )
                    .unwrap();
                if finished {
                    break;
                }
            }
            requests
        });
        let result = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            source.clone(),
            Intent::Restore,
            None,
            false,
            None,
            Some(AttachmentTarget::Upgrade(Box::new(expected.clone()))),
            |_| {},
        );
        let requests = worker.join().unwrap();
        let count = match case {
            6 => 0,
            3 => 1,
            1 | 2 => 2,
            _ => 3,
        };
        assert_eq!(requests.len(), count, "case {case}");
        if case == 0 || case == 7 {
            let handle = result.unwrap();
            assert_eq!(handle.session(), expected);
            assert_eq!(handle.upgrade_recovery(), Some(&(source, expected)));
        } else {
            assert!(result.is_err(), "case {case} must refuse");
        }
    }
}

#[test]
fn retained_reset_candidates_reject_changed_configuration_before_attach() {
    let live = host_proof("live");
    let mut source = omp_card(Some(CONVERSATION), Some(host_proof("prior")));
    source.launch.provider = crate::agent::Provider::Claude;
    source.launch.recipe.program = "claude".into();
    source.native_continuity = super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut resolved = source.clone();
    resolved.proof = Some(live.clone());
    resolved.launch.session_id = Some("22222222-2222-4222-8222-222222222222".into());
    for mutation in 0..9 {
        let mut changed = resolved.clone();
        match mutation {
            0 => {
                changed
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
            }
            1 => changed.launch.recipe.working_directory = "/other-project".into(),
            2 => changed.launch.recipe.program = "other-provider".into(),
            3 => changed.launch.recipe.arguments.push("--other-model".into()),
            4 => changed.launch.provider = crate::agent::Provider::Omp,
            5 => {
                changed.native_continuity =
                    super::super::NativeContinuity::RetainedClaudeActor { protocol: 1 }
            }
            6 => changed.launch.session_id = Some("invalid-uuid".into()),
            7 => changed.proof.as_mut().unwrap().boot_id = "other-boot".into(),
            _ => changed.id = TerminalId::new(),
        }
        let (outcome, _, candidate) = negotiate_with_recovery(
            &live,
            source.clone(),
            ServerMessage::Response {
                response: ServerResponse::UpgradeChatResolved { session: changed },
            },
        );
        assert!(outcome.is_err(), "mutation {mutation}");
        assert!(
            candidate.is_none(),
            "invalid resolution cannot become a recovery candidate"
        );
    }
}

#[test]
fn a_retained_conversation_can_reopen_read_only_after_a_new_boot() {
    let mut source = omp_card(Some(CONVERSATION), Some(host_proof("prior")));
    source.proof.as_mut().unwrap().boot_id = "prior-boot".into();
    source.launch.provider = crate::agent::Provider::Claude;
    source.launch.recipe.program = "claude".into();
    source.native_continuity = super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let mut resolved = source.clone();
    resolved.proof = Some(host_proof("live"));
    resolved.native_continuity = super::super::NativeContinuity::ReconnectOnly;

    let body = Snapshot {
        session_id: resolved.launch.session_id.clone(),
        exited: true,
        read_only_reason: Some("Saved automation transcript".into()),
        ..Default::default()
    };
    let witness = UpgradeRecovery::confirmed(source.clone(), resolved.clone(), &resolved, &body)
        .expect("the exact exited reader may reissue its saved conversation");
    assert!(witness.validate());

    let writable = Snapshot {
        read_only_reason: None,
        ..body.clone()
    };
    assert!(
        UpgradeRecovery::confirmed(source.clone(), resolved.clone(), &resolved, &writable).is_err()
    );
    let changed_thread = Session {
        launch: crate::chat::Launch {
            session_id: Some("22222222-2222-4222-8222-222222222222".into()),
            ..resolved.launch.clone()
        },
        ..resolved
    };
    assert!(!UpgradeRecovery::is_candidate(&source, &changed_thread));

    let source = omp_card(None, Some(host_proof("prior")));
    assert!(
        !UpgradeRecovery::is_candidate(&source, &source),
        "a repeated descriptor must keep the live attachment"
    );
    let resolved = Session {
        proof: Some(host_proof("live")),
        ..source.clone()
    };
    let archived = Snapshot {
        session_id: None,
        ..body
    };
    assert!(
        UpgradeRecovery::confirmed(source, resolved.clone(), &resolved, &archived)
            .expect("the exact archived pane does not need a resumable provider ID")
            .validate()
    );
}

#[test]
fn retained_reset_witness_requires_exact_attachment_and_snapshot_confirmation() {
    for mismatch in 0..3 {
        let mut source = omp_card(Some(CONVERSATION), Some(host_proof("prior")));
        source.launch.provider = crate::agent::Provider::Claude;
        source.launch.recipe.program = "claude".into();
        source.native_continuity =
            super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let mut resolved = source.clone();
        resolved.proof = Some(host_proof("live"));
        resolved.launch.session_id = Some("22222222-2222-4222-8222-222222222222".into());
        assert!(!super::super::is_upgrade_recovery(&source, &resolved));
        assert!(!super::super::is_upgrade_identity_learning(
            &source, &resolved
        ));
        let result = restore_with_lineage(source.clone(), Some(resolved.clone()), move |request| {
            let ClientRequest::ChatAttach { mut session } = request else {
                panic!("resolved recovery must attach without starting");
            };
            let mut snapshot = Snapshot {
                session_id: session.launch.session_id.clone(),
                ..Default::default()
            };
            match mismatch {
                1 => {
                    session
                        .launch
                        .recipe
                        .environment
                        .insert("CLAUDE_CONFIG_DIR".into(), "/other-account".into());
                }
                2 => snapshot.session_id = Some(CONVERSATION.into()),
                _ => {}
            }
            ServerMessage::Response {
                response: ServerResponse::ChatAttached { session, snapshot },
            }
        });
        if mismatch == 0 {
            let handle = result.unwrap();
            let witness = handle.authenticated_upgrade_recovery().unwrap();
            assert_eq!(witness.source(), &source);
            assert_eq!(witness.replacement(), &resolved);
            assert!(matches!(
                witness.kind,
                UpgradeRecoveryKind::BoundRetainedReset
            ));
        } else {
            assert!(result.is_err(), "mismatch {mismatch}");
        }
    }
}

#[test]
fn upgrade_provenance_requires_the_exact_attached_descriptor_and_confirmation() {
    for mismatch in 0..3 {
        let source = omp_card(Some(CONVERSATION), Some(host_proof("prior")));
        let mut resolved = source.clone();
        resolved.proof = Some(host_proof("live"));
        resolved.launch.session_id = Some(CONVERSATION.into());
        let result = restore_with_lineage(source.clone(), Some(resolved.clone()), move |request| {
            let ClientRequest::ChatAttach { mut session } = request else {
                panic!("expected exact attach")
            };
            let mut snapshot = Snapshot {
                session_id: session.launch.session_id.clone(),
                ..Default::default()
            };
            match mismatch {
                1 => {
                    session
                        .launch
                        .recipe
                        .environment
                        .insert("ACCOUNT_HOME".into(), "/other".into());
                }
                2 => snapshot.session_id = Some("unconfirmed-other-thread".into()),
                _ => {}
            }
            ServerMessage::Response {
                response: ServerResponse::ChatAttached { session, snapshot },
            }
        });
        if mismatch == 0 {
            assert_eq!(
                result.unwrap().upgrade_recovery(),
                Some(&(source, resolved))
            );
        } else {
            assert!(result.is_err(), "mismatch {mismatch}");
        }
    }
}

/// Retry is offered only when the daemon says running the same resume
/// can help. Both paths keep its original diagnostic for the reader.
#[test]
fn a_refused_resume_honors_the_daemons_retryability_and_keeps_its_words() {
    let reason = "Cannot join existing Codex daemon for this thread";
    for (retryable, recovery) in [
        (false, crate::chat::Recovery::Blocked),
        (true, crate::chat::Recovery::Retry),
    ] {
        let failure = restore_against(
            omp_card(Some(CONVERSATION), Some(host_proof("before-the-update"))),
            move |_| {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::TerminalUnavailable,
                    reason,
                    retryable,
                ))
            },
        )
        .err()
        .expect("the daemon refused this resume");
        assert_eq!(failure.message, reason);
        assert_eq!(failure.recovery, recovery, "retryable={retryable}");
    }
}

/// A conversation the provider has not named yet - one still loading, or
/// one whose resume is about to fail - must not overwrite the identifier
/// the card needs for its next attempt, or one failed restore would turn a
/// recoverable conversation into a permanently blank card.
#[test]
fn a_resume_that_names_no_conversation_yet_keeps_the_saved_one() {
    let handle = restore_against(
        omp_card(Some(CONVERSATION), Some(host_proof("before-the-update"))),
        |request| {
            let ClientRequest::ChatStart { session, .. } = request else {
                panic!("a saved conversation is resumed by starting the provider on it");
            };
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            }
        },
    )
    .expect("the daemon accepted this resume");
    assert_eq!(
        handle.session().launch.session_id.as_deref(),
        Some(CONVERSATION)
    );
}
#[test]
fn a_read_ahead_is_one_quiet_read_of_a_hidden_chat() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (attached_tx, attached) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        let reply = |server: &mut UnixStream, codec: &mut FrameCodec, id, message| {
            handoff_reply(server, codec, id, &handoff_proof(), message);
        };
        let changed = |server: &mut UnixStream, codec: &mut FrameCodec| {
            reply(server, codec, None, ServerMessage::ChatChanged { chat_id });
        };
        reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            },
        );
        let activity = |server: &mut UnixStream, codec: &mut FrameCodec, generation: u64| {
            let state = if generation.is_multiple_of(2) {
                crate::agent::ActivityState::Question
            } else {
                crate::agent::ActivityState::Approval
            };
            let message = ServerMessage::ChatActivity {
                chat_id,
                state,
                generation,
                background: None,
            };
            reply(server, codec, None, message);
        };
        attached.recv().unwrap();
        activity(&mut server, &mut codec, 2);
        let mut reads = 0;
        let mut next = |server: &mut UnixStream| -> Option<ClientRequest> {
            let envelope: Option<ClientEnvelope> = codec.read(server).unwrap();
            let envelope = envelope?;
            if let ClientRequest::ChatRead {
                after_generation, ..
            } = &envelope.request
            {
                reads += 1;
                let newer = (*after_generation != Some(2)).then(|| Snapshot {
                    generation: 2,
                    items: vec![retirement_text("answer".into())],
                    ..Default::default()
                });
                let answer = if reads == 2 {
                    ServerMessage::Error(ipc::ProtocolError::new(
                        ipc::ProtocolErrorCode::Internal,
                        "refused",
                        false,
                    ))
                } else {
                    ServerMessage::Response {
                        response: ServerResponse::ChatSnapshot {
                            chat_id,
                            snapshot: newer,
                        },
                    }
                };
                if reads == 3 {
                    // Nothing follows it, so that nothing is still on its
                    // way when the client goes.
                    reply(server, &mut codec, Some(envelope.request_id), answer);
                    return Some(envelope.request);
                }
                // The conversation goes on while it is read, and after.
                changed(server, &mut codec);
                reply(server, &mut codec, Some(envelope.request_id), answer);
                changed(server, &mut codec);
                // Whatever the read woke comes before this edge.
                activity(server, &mut codec, 2 + reads);
            }
            Some(envelope.request)
        };
        let visibility = |request| match request {
            Some(ClientRequest::ChatVisibility { visible, .. }) => visible,
            request => panic!("a visibility expected, not {request:?}"),
        };
        let read = |request| match request {
            Some(ClientRequest::ChatRead {
                after_generation, ..
            }) => after_generation,
            request => panic!("a read expected, not {request:?}"),
        };
        assert!(visibility(next(&mut server)));
        assert_eq!(read(next(&mut server)), Some(1));
        assert!(!visibility(next(&mut server)), "it is followed no further");
        assert!(visibility(next(&mut server)));
        assert_eq!(read(next(&mut server)), Some(2));
        assert!(!visibility(next(&mut server)), "a refusal ends it too");
        assert!(visibility(next(&mut server)), "it is shown");
        assert_eq!(read(next(&mut server)), None);
        assert!(next(&mut server).is_none(), "showing it is one read");
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    let next = || wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // It holds all there is, so this asks the daemon for nothing.
    handle.read_ahead().unwrap();
    attached_tx.send(()).unwrap();
    assert!(matches!(next(), Wake::Activity), "its agent went on");
    handle.take_activity();
    handle.read_ahead().unwrap();
    assert!(
        matches!(next(), Wake::Observed),
        "it had output while hidden"
    );
    assert!(matches!(next(), Wake::HiddenBodyGrew));
    assert_eq!(handle.body_bytes(), "answer".len());
    assert!(matches!(next(), Wake::Activity), "no presentation wake");
    // As the window does with the wake; the next one waits for that.
    handle.take_activity();
    assert_eq!(handle.snapshot().generation, 2);
    assert!(handle.resident_snapshot_with_clock().is_some());
    // Only once the daemon was told, so that asking again is another edge.
    let hidden = || {
        while handle.inner.wire.lock().unwrap().announced {
            thread::yield_now();
        }
    };
    hidden();
    handle.read_ahead().unwrap();
    assert!(matches!(next(), Wake::Activity), "no growth on refusal");
    assert_eq!(handle.snapshot().error, None, "nobody asked to see it");
    hidden();
    handle.set_interest(true, true).unwrap();
    assert!(matches!(next(), Wake::Changed), "what it holds is shown");
    assert!(matches!(next(), Wake::Changed), "and then what it reads");
    assert!(!handle.is_behind());
    drop(handle);
    worker.join().unwrap();
}

#[test]
fn a_chat_shown_again_is_behind_until_a_read_is_answered_in_sight() {
    let reads = Reads::new(
        Arc::new(Publications::new(Snapshot::default())),
        Arc::new(AtomicBool::new(true)),
        false,
        crate::chat::lean::SectionDigests::default(),
    );
    let visible = AtomicBool::new(false);
    assert!(!reads.left_behind());
    reads.fall_behind();
    assert!(reads.left_behind(), "a read is to be made");
    reads.mark_due();
    assert!(!reads.left_behind(), "one is");
    {
        let mut state = reads.state();
        state.due = false;
        state.pending = Some(SentRead { id: 1, hidings: 0 });
    }
    assert!(!reads.left_behind(), "one is on its way");
    assert!(!reads.catch_up(&visible), "answered out of sight");
    assert!(reads.state().behind);
    visible.store(true, Ordering::Release);
    assert!(reads.catch_up(&visible));
    assert!(!reads.state().behind);
    assert!(!reads.catch_up(&visible), "it was already caught up");
}

#[test]
fn hidden_wire_client_releases_history_and_reveals_at_the_same_generation() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (hidden_tx, hidden_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("live");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        let snapshot = || Snapshot {
            generation: 41,
            session_id: Some("exact-session".into()),
            ready: true,
            items: vec![Arc::new(super::super::Item {
                id: "history".into(),
                role: super::super::Role::Assistant,
                content: super::super::ItemContent::Text {
                    text: "body".repeat(64 * 1024),
                    thinking: false,
                    phase: Default::default(),
                },
                started_at: None,
                at: None,
            })],
            ..Default::default()
        };
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: snapshot(),
                },
            },
        );
        let hidden: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            hidden.request,
            ClientRequest::ChatVisibility { visible: false, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(hidden.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        hidden_tx.send(()).unwrap();
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(shown.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        // Showing the chat asks for its body at once, without waiting for
        // the daemon to announce a change.
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                read.request,
                ClientRequest::ChatRead {
                    after_generation: None,
                    ..
                }
            ),
            "the current generation is metadata only and cannot suppress hydration"
        );
        // The daemon announces a change for the visible frame all the same,
        // and the read that makes finds the body just sent unchanged.
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(snapshot()),
                },
            },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ChatRead {
                after_generation: Some(41),
                ..
            }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
            },
        );
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    let body = Arc::downgrade(&handle.snapshot().items[0]);
    let installed = handle.inner.publication.current.load_full();
    let (released, retirement) = std::sync::mpsc::channel();
    *installed.retirement_complete.lock().unwrap() = Some(released);
    drop(installed);
    handle.set_visible(false).unwrap();
    hidden_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // The actual wire hide edge no longer implies that the independent
    // local disposal owner has completed. Wait for that exact payload,
    // then retain the same real Weak-body release/residency oracles.
    retirement.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(handle.snapshot().generation, 41);
    assert_eq!(
        handle.snapshot().session_id.as_deref(),
        Some("exact-session")
    );
    assert!(body.upgrade().is_none());
    assert!(handle.resident_snapshot_with_clock().is_none());
    handle.set_visible(true).unwrap();
    while handle.resident_snapshot_with_clock().is_none() {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(handle.snapshot().generation, 41);
    assert_eq!(handle.snapshot().transcript_bytes(), 256 * 1024);
    done_tx.send(()).unwrap();
    worker.join().unwrap();
    while !matches!(
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Wake::Disconnected(_)
    ) {}
    assert!(handle.set_visible(false).is_err());
    assert_eq!(
        handle.snapshot().transcript_bytes(),
        256 * 1024,
        "an unreachable daemon cannot rehydrate the last readable publication yet"
    );
}

#[test]
fn a_read_refused_because_the_chat_just_hid_leaves_its_kept_body_unmarked() {
    use super::super::{Item, ItemContent, Role};
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
    let answer = Arc::new(Item {
        id: "answer".into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: "The kept answer.".into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    });
    let body = answer.clone();
    let (client, mut server) = UnixStream::pair().unwrap();
    let (stage_tx, stage_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("hide-race");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let accepted = || ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            },
        );
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(&mut codec, &mut server, Some(shown.request_id), accepted());
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(Snapshot {
                        generation: 2,
                        ready: true,
                        items: vec![body],
                        ..Default::default()
                    }),
                },
            },
        );
        // Something changed; the client reads, and hides before the
        // daemon answers, so the daemon refuses the read.
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let raced: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(raced.request, ClientRequest::ChatRead { .. }));
        stage_tx.send(()).unwrap();
        let hidden: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            hidden.request,
            ClientRequest::ChatVisibility { visible: false, .. }
        ));
        respond(&mut codec, &mut server, Some(hidden.request_id), accepted());
        respond(
            &mut codec,
            &mut server,
            Some(raced.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Hidden chat has no presentation stream; make it visible before reading",
                false,
            )),
        );
        // An ordered edge: the client has consumed the refusal.
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatActivity {
                chat_id,
                state: ActivityState::Working,
                generation: 2,
                background: None,
            },
        );
        // Shown again, it reads after the body it kept.
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(&mut codec, &mut server, Some(shown.request_id), accepted());
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                read.request,
                ClientRequest::ChatRead {
                    after_generation: Some(2),
                    ..
                }
            ),
            "the kept body stays the base to read after"
        );
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
            },
        );
        stage_tx.send(()).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    handle.set_interest(true, true).unwrap();
    while handle.resident_snapshot_with_clock().is_none() {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (shown, _) = handle.resident_snapshot_with_clock().unwrap();
    assert_eq!(shown.items[0].content, answer.content);
    // Hidden but keeping its body, as a warm chat does.
    handle.set_interest(false, true).unwrap();
    while !matches!(
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Wake::Activity
    ) {}
    let (kept, _) = handle.resident_snapshot_with_clock().expect("a kept body");
    assert_eq!(
        kept.error, None,
        "a refused stale read is not the chat's error"
    );
    assert!(
        Arc::ptr_eq(&kept.items[0], &shown.items[0]),
        "the body is the one kept, not one read again"
    );
    handle.set_interest(true, true).unwrap();
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.join().unwrap();
    assert_eq!(handle.snapshot().error, None);
}

#[test]
fn a_read_refused_after_a_hide_the_chat_has_undone_is_made_again() {
    use super::super::{Item, ItemContent, Role};
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
    let answer = Arc::new(Item {
        id: "answer".into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: "The kept answer.".into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    });
    let body = answer.clone();
    let (client, mut server) = UnixStream::pair().unwrap();
    let (stage_tx, stage_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("hide-show-race");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let accepted = || ServerMessage::Response {
            response: ServerResponse::Accepted,
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            },
        );
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(&mut codec, &mut server, Some(shown.request_id), accepted());
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(Snapshot {
                        generation: 2,
                        ready: true,
                        items: vec![body],
                        ..Default::default()
                    }),
                },
            },
        );
        // Something changed; the client reads, and hides before the
        // daemon answers, so the daemon refuses the read.
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let raced: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(raced.request, ClientRequest::ChatRead { .. }));
        stage_tx.send(()).unwrap();
        let hidden: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            hidden.request,
            ClientRequest::ChatVisibility { visible: false, .. }
        ));
        respond(&mut codec, &mut server, Some(hidden.request_id), accepted());
        stage_tx.send(()).unwrap();
        // The reader shows the chat again before the refusal arrives.
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(&mut codec, &mut server, Some(shown.request_id), accepted());
        respond(
            &mut codec,
            &mut server,
            Some(raced.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Hidden chat has no presentation stream; make it visible before reading",
                false,
            )),
        );
        // The refused read is made again, after the body kept.
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                read.request,
                ClientRequest::ChatRead {
                    after_generation: Some(2),
                    ..
                }
            ),
            "the refused read is made again after the kept body"
        );
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
            },
        );
        stage_tx.send(()).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    handle.set_interest(true, true).unwrap();
    while handle.resident_snapshot_with_clock().is_none() {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (shown, _) = handle.resident_snapshot_with_clock().unwrap();
    assert_eq!(shown.items[0].content, answer.content);
    // Hidden, keeping its body as a warm chat does, and shown again
    // before the daemon's refusal of the raced read arrives.
    handle.set_interest(false, true).unwrap();
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    handle.set_interest(true, true).unwrap();
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    worker.join().unwrap();
    let (kept, _) = handle.resident_snapshot_with_clock().expect("a kept body");
    assert_eq!(
        kept.error, None,
        "a refused raced read is not the chat's error"
    );
    assert!(Arc::ptr_eq(&kept.items[0], &shown.items[0]));
}

/// A read the daemon could not answer, such as one a slow helper missed, is
/// the chat's error until a read succeeds. The next read asks for everything,
/// so the error clears even when nothing in the conversation changed.
#[test]
fn a_failed_read_clears_on_the_next_read_although_nothing_changed() {
    read_fails_once(false);
}

/// A read the busy agent's process missed, and that the daemon will ask for
/// again, leaves the conversation showing until it has missed reads for a
/// while; the next read still asks for everything.
#[test]
fn a_read_the_busy_agent_missed_once_is_not_shown_as_a_failure() {
    read_fails_once(true);
}

fn read_fails_once(retryable: bool) {
    use super::super::{Item, ItemContent, Role};
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};
    let failed = format!(
        "{} during the `presentation_binary` request",
        crate::chat::failure::actor_transport::DEADLINE
    );
    let answer = Arc::new(Item {
        id: "answer".into(),
        role: Role::Assistant,
        content: ItemContent::Text {
            text: "The kept answer.".into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    });
    let body = answer.clone();
    let reported = failed.clone();
    let (client, mut server) = UnixStream::pair().unwrap();
    let (stage_tx, stage_rx) = std::sync::mpsc::channel();
    let (advance_tx, advance_rx) = std::sync::mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("failed-read");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let full = |body: Arc<Item>| {
            Some(Snapshot {
                generation: 2,
                ready: true,
                items: vec![body],
                ..Default::default()
            })
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            },
        );
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(shown.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: full(body.clone()),
                },
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let missed: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            missed.request,
            ClientRequest::ChatRead {
                after_generation: Some(2),
                ..
            }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(missed.request_id),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::TerminalUnavailable,
                reported,
                retryable,
            )),
        );
        // The helper answers again and its owner asks for another read.
        if !retryable {
            advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let again: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                again.request,
                ClientRequest::ChatRead {
                    after_generation: None,
                    ..
                }
            ),
            "an unchanged answer could not clear the failed read"
        );
        respond(
            &mut codec,
            &mut server,
            Some(again.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: full(body),
                },
            },
        );
        stage_tx.send(()).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    handle.set_interest(true, true).unwrap();
    let shown = |handle: &ClientHandle| handle.resident_snapshot_with_clock().map(|(s, _)| s);
    if !retryable {
        while shown(&handle).is_none_or(|snapshot| snapshot.error.is_none()) {
            wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let missed = shown(&handle).unwrap();
        assert_eq!(missed.error.as_deref(), Some(failed.as_str()));
        assert!(!missed.ready);
        assert_eq!(
            missed.items[0].content, answer.content,
            "the transcript is kept"
        );
        advance_tx.send(()).unwrap();
    }
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    while shown(&handle).is_some_and(|snapshot| snapshot.error.is_some()) {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    worker.join().unwrap();
    let recovered = shown(&handle).unwrap();
    assert!(recovered.ready);
    assert_eq!(recovered.items[0].content, answer.content);
}

#[test]
fn hidden_control_subscribers_advance_metadata_without_rehydration_loops() {
    use super::super::{
        Item, ItemContent, Role,
        presentation::{ItemChange, Presentation},
    };
    let (client, mut server) = UnixStream::pair().unwrap();
    let (advance_tx, advance_rx) = std::sync::mpsc::channel();
    let (stage_tx, stage_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("control-reader");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("chat start expected");
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            },
        );
        let interested: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            interested.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(interested.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ChatRead {
                after_generation: Some(1),
                ..
            }
        ));
        let prompt = Item {
            id: "received-prompt".into(),
            role: Role::User,
            content: ItemContent::Text {
                text: "prompt".repeat(64 * 1024),
                thinking: false,
                phase: Default::default(),
            },
            started_at: None,
            at: None,
        };
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatUpdate {
                    chat_id,
                    update: Presentation {
                        base_generation: 99,
                        file_changes_unchanged: true,
                        metadata: Snapshot {
                            generation: 100,
                            ready: true,
                            ..Default::default()
                        },
                        order: vec![],
                        changes: vec![],
                        children: vec![],
                    },
                },
            },
        );
        let resync: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                resync.request,
                ClientRequest::ChatRead {
                    after_generation: None,
                    ..
                }
            ),
            "hidden controls must reject an update with a mismatched metadata base"
        );
        respond(
            &mut codec,
            &mut server,
            Some(resync.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(Snapshot {
                        generation: 1,
                        ..Default::default()
                    }),
                },
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ChatRead {
                after_generation: Some(1),
                ..
            }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatUpdate {
                    chat_id,
                    update: Presentation {
                        base_generation: 1,
                        file_changes_unchanged: true,
                        metadata: Snapshot {
                            generation: 2,
                            ready: true,
                            ..Default::default()
                        },
                        order: vec![prompt.id.clone()],
                        changes: vec![ItemChange::Replace(prompt.clone())],
                        children: vec![],
                    },
                },
            },
        );
        let command: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(&command.request, ClientRequest::ChatCommand {
            command: Command::Prompt { text, .. }, ..
        } if text.len() > 1024 * 1024));
        respond(
            &mut codec,
            &mut server,
            Some(command.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let unchanged: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                unchanged.request,
                ClientRequest::ChatRead {
                    after_generation: Some(2),
                    ..
                }
            ),
            "discarded bodies must not cause hidden control resync loops"
        );
        respond(
            &mut codec,
            &mut server,
            Some(unchanged.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: None,
                },
            },
        );
        // This ordered control edge lets the client prove it consumed the
        // unchanged response while still hidden before requesting reveal.
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatActivity {
                chat_id,
                state: ActivityState::Working,
                generation: 2,
                background: None,
            },
        );
        stage_tx.send(()).unwrap();
        // The next frame must be reveal, not another automatic full read.
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(shown.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ChatRead {
                after_generation: None,
                ..
            }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(Snapshot {
                        generation: 2,
                        ready: true,
                        items: vec![Arc::new(prompt)],
                        ..Default::default()
                    }),
                },
            },
        );
        advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    {
        let mut wire = handle.inner.wire.lock().unwrap();
        wire.codec
            .write(&mut std::io::sink(), &"large prompt".repeat(128 * 1024))
            .unwrap();
        assert!(wire.codec.buffer_capacities_for_test().1 > 1024 * 1024);
    }
    handle.set_interest(true, false).unwrap();
    while handle.snapshot().generation != 2 {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle
        .inner
        .wire
        .lock()
        .unwrap()
        .codec
        .buffer_capacities_for_test()
        .1
        > 256 * 1024
    {
        assert!(
            Instant::now() < deadline,
            "hidden interested transport retained its large prompt buffer"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(handle.snapshot().ready);
    assert_eq!(handle.snapshot().transcript_bytes(), 0);
    assert!(handle.has_observed_user_item());
    assert!(handle.resident_snapshot_with_clock().is_none());
    handle
        .send(Command::Prompt {
            text: "large prompt".repeat(128 * 1024),
            attachments: vec![],
            mode: super::super::PromptMode::Send,
        })
        .unwrap();
    assert!(
        handle
            .inner
            .wire
            .lock()
            .unwrap()
            .codec
            .buffer_capacities_for_test()
            .1
            <= 256 * 1024,
        "new large hidden commands release scratch without another visibility transition"
    );
    advance_tx.send(()).unwrap();
    stage_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    while !matches!(
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        Wake::Activity
    ) {}
    handle.set_visible(true).unwrap();
    while handle.resident_snapshot_with_clock().is_none() {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(handle.snapshot().generation, 2);
    assert_eq!(handle.snapshot().transcript_bytes(), 6 * 64 * 1024);
    advance_tx.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn final_wire_body_respects_frozen_handoff_and_keeps_ordinary_cold_fallback() {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        Visible,
        HiddenBeforeClose,
        HiddenAfterClose,
        FrozenBeforeClose,
        FrozenDuringFinalDerivation,
        NewLiveBodyConsumer,
    }
    for case in [
        Case::Visible,
        Case::HiddenBeforeClose,
        Case::HiddenAfterClose,
        Case::FrozenBeforeClose,
        Case::FrozenDuringFinalDerivation,
        Case::NewLiveBodyConsumer,
    ] {
        let item = |body: &str| {
            Arc::new(super::super::Item {
                id: "final-body".into(),
                role: super::super::Role::Assistant,
                started_at: None,
                at: None,
                content: super::super::ItemContent::Text {
                    text: body.into(),
                    thinking: false,
                    phase: Default::default(),
                },
            })
        };
        let initial = Snapshot {
            generation: 1,
            sampled_at: Some(1_000),
            ready: true,
            items: vec![item("original readable source")],
            ..Default::default()
        };
        // Final identity/control state remains authoritative even when its
        // generation is older and body ownership has moved to the UI.
        let final_snapshot = Snapshot {
            generation: 0,
            session_id: Some("final-session".into()),
            exited: true,
            error: Some("Final close reason".into()),
            items: vec![item("final readable source")],
            ..Default::default()
        };
        let (client, mut server) = UnixStream::pair().unwrap();
        let (send_tx, send_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = host_proof("final-body-policy");
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let respond =
                |codec: &mut FrameCodec, server: &mut UnixStream, request_id, response| {
                    codec
                        .write(
                            server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id,
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                };
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                Some(connect.request_id),
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            );
            let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let ClientRequest::ChatStart { session, .. } = start.request else {
                panic!("expected start")
            };
            let chat_id = session.id;
            respond(
                &mut codec,
                &mut server,
                Some(start.request_id),
                ServerResponse::ChatAttached {
                    session,
                    snapshot: initial,
                },
            );
            send_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            respond(
                &mut codec,
                &mut server,
                None,
                ServerResponse::ChatClosed {
                    chat_id,
                    snapshot: final_snapshot,
                },
            );
        });
        let (wake_tx, wake_rx) = std::sync::mpsc::channel();
        let handle = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            omp_card(None, None),
            Intent::Start,
            None,
            false,
            None,
            None,
            move |wake| {
                let _ = wake_tx.send(wake);
            },
        )
        .unwrap();
        match case {
            Case::HiddenBeforeClose => handle.set_visible(false).unwrap(),
            Case::FrozenBeforeClose => handle.hand_off_source_body().unwrap(),
            Case::NewLiveBodyConsumer => {
                handle.hand_off_source_body().unwrap();
                handle.set_interest(true, true).unwrap();
            }
            _ => {}
        }
        let gate = if matches!(case, Case::FrozenDuringFinalDerivation) {
            let (paused_tx, paused_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            REPLACEMENT_GATES.lock().unwrap().insert(
                Arc::as_ptr(&handle.inner.publication) as usize,
                (paused_tx, resume_rx),
            );
            Some((paused_rx, resume_tx))
        } else {
            None
        };
        send_tx.send(()).unwrap();
        if let Some((paused_rx, resume_tx)) = gate {
            paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(!handle.is_connected());
            assert!(handle.hand_off_source_body().is_err());
            assert!(!handle.inner.body_requested.load(Ordering::Acquire));
            assert!(handle.resident_snapshot_with_clock().is_none());
            resume_tx.send(()).unwrap();
        }
        while handle.snapshot().generation != 0 {
            wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        worker.join().unwrap();
        assert!(!handle.is_connected());
        if matches!(case, Case::HiddenAfterClose) {
            assert!(handle.set_visible(false).is_err());
        }
        let snapshot = handle.snapshot();
        assert_eq!(
            snapshot.session_id.as_deref(),
            Some("final-session"),
            "{case:?}"
        );
        assert!(snapshot.exited && !snapshot.ready, "{case:?}");
        assert_eq!(
            snapshot.error.as_deref(),
            Some("Final close reason"),
            "{case:?}"
        );
        assert_eq!(handle.snapshot_with_clock().1.unwrap().sampled_at, 1_000);
        let frozen = matches!(
            case,
            Case::FrozenBeforeClose | Case::FrozenDuringFinalDerivation
        );
        assert_eq!(
            handle.resident_snapshot_with_clock().is_none(),
            frozen,
            "{case:?}"
        );
        if frozen {
            assert_eq!(snapshot.transcript_bytes(), 0, "{case:?}");
            assert!(handle.inner.publication.current.load().lineage.is_empty());
        } else {
            // An ordinary cold kept card reveals from this final body;
            // its daemon/actor has already closed and cannot hydrate it.
            let (readable, _) = handle.resident_snapshot_with_clock().unwrap();
            assert!(
                matches!(&readable.items[0].content,
                super::super::ItemContent::Text { text, .. } if text == "final readable source"),
                "{case:?}"
            );
        }
    }
}

fn paused_wire_publication(visibility: Option<bool>) {
    use crate::chat::{
        Item, ItemContent, Role,
        presentation::{ItemChange, Presentation},
    };
    let text = |id: &str, body: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: Default::default(),
        },
    };
    let initial = Snapshot {
        generation: 1,
        sampled_at: Some(1_000),
        items: vec![Arc::new(text("live", "hello"))],
        ..Default::default()
    };
    let update = Presentation {
        file_changes_unchanged: false,
        base_generation: 1,
        metadata: Snapshot {
            sampled_at: Some(50_000),
            generation: 2,
            ..Default::default()
        },
        order: vec!["live".into()],
        changes: vec![ItemChange::between(
            Some(&initial.items[0]),
            &text("live", "hello tail"),
        )],
        children: vec![],
    };
    let card = omp_card(None, None);
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    PUBLICATION_GATES
        .lock()
        .unwrap()
        .insert(card.id, (paused_tx, resume_rx));
    let (client, mut server) = UnixStream::pair().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (resync_tx, resync_rx) = std::sync::mpsc::channel();
    let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("live");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("expected new chat")
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: initial,
                },
            },
        );
        let visible: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            visible.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::Response {
                response: ServerResponse::ChatUpdate { chat_id, update },
            },
        );
        if visibility == Some(true) {
            loop {
                let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
                match request.request {
                    ClientRequest::ChatVisibility { visible: true, .. } => {
                        // A read deferred while the daemon sees the chat as
                        // hidden resumes on its presentation notification.
                        respond(
                            &mut codec,
                            &mut server,
                            None,
                            ServerMessage::ChatChanged { chat_id },
                        );
                    }
                    ClientRequest::ChatVisibility { visible: false, .. } => {}
                    ClientRequest::ChatRead {
                        after_generation, ..
                    } => {
                        assert_eq!(
                            after_generation, None,
                            "a hide/reveal collision requires unconditional body hydration"
                        );
                        resync_tx.send(()).unwrap();
                        hydrate_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        respond(
                            &mut codec,
                            &mut server,
                            Some(request.request_id),
                            ServerMessage::Response {
                                response: ServerResponse::ChatSnapshot {
                                    chat_id,
                                    snapshot: Some(Snapshot {
                                        generation: 2,
                                        sampled_at: Some(50_000),
                                        items: vec![Arc::new(text("live", "hello tail"))],
                                        ..Default::default()
                                    }),
                                },
                            },
                        );
                        break;
                    }
                    other => panic!("unexpected request during body resync: {other:?}"),
                }
            }
        }
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        card,
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    let installed = handle.snapshot_with_clock();
    handle.set_visible(true).unwrap();
    paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // The reader now holds a derived publication it has not installed.
    let (read_tx, read_rx) = std::sync::mpsc::channel();
    let ui = handle.clone();
    let reading = thread::spawn(move || {
        let (snapshot, clock) = ui.snapshot_with_clock();
        let session = ui.session();
        let resident = ui.resident_snapshot_with_clock().unwrap();
        assert!(!ui.known_append(&snapshot.items[0], &snapshot.items[0]));
        let _ = read_tx.send((snapshot, clock, session, ui.snapshot(), resident));
    });
    let (snapshot, clock, session, plain, resident) = read_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("presentation reads must not wait for the connection reader");
    reading.join().unwrap();
    assert!(Arc::ptr_eq(&snapshot, &installed.0));
    assert!(Arc::ptr_eq(&plain, &installed.0));
    assert_eq!(snapshot.generation, 1);
    assert_eq!(clock.unwrap().sampled_at, 1_000);
    assert_eq!(session.id, handle.inner.id);
    assert!(Arc::ptr_eq(&resident.0, &installed.0));
    assert_eq!(resident.1.unwrap().sampled_at, 1_000);
    if let Some(reveal) = visibility {
        // Hide must finish while the source reader is still paused.
        let (hidden_tx, hidden_rx) = std::sync::mpsc::channel();
        let hidden = handle.clone();
        let hiding = thread::spawn(move || {
            hidden.set_visible(false).unwrap();
            if reveal {
                hidden.set_visible(true).unwrap();
            }
            hidden_tx.send(()).unwrap();
        });
        hidden_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("hide must not wait for body derivation");
        hiding.join().unwrap();
        assert_eq!(handle.snapshot().transcript_bytes(), 0);
        assert_eq!(handle.snapshot_with_clock().1.unwrap().sampled_at, 1_000);
        assert!(handle.resident_snapshot_with_clock().is_none());
    }
    resume_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while handle.snapshot().generation != 2 {
        assert!(
            Instant::now() < until,
            "derived publication was not committed"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let mut metadata_clock = None;
    if visibility.is_some() {
        let state = handle.inner.publication.current.load_full();
        assert!(
            !state.resident,
            "a pre-hide derived body must not be installed after hide or hide/reveal"
        );
        assert_eq!(state.snapshot.transcript_bytes(), 0);
        assert!(
            state.lineage.is_empty(),
            "hidden metadata cannot authorize an append across eviction"
        );
        assert_eq!(state.clock.unwrap().sampled_at, 50_000);
        metadata_clock = state.clock;
        if visibility == Some(true) {
            resync_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(handle.resident_snapshot_with_clock().is_none());
            hydrate_tx.send(()).unwrap();
            while handle.resident_snapshot_with_clock().is_none() {
                wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    }
    let (published, clock) = handle.snapshot_with_clock();
    if visibility != Some(false) {
        assert!(
            matches!(&published.items[0].content, ItemContent::Text { text, .. } if text == "hello tail")
        );
        assert_eq!(
            handle.known_append(&installed.0.items[0], &published.items[0]),
            visibility.is_none()
        );
    }
    assert_eq!(published.sampled_at, Some(50_000));
    let clock = clock.unwrap();
    if visibility == Some(true) {
        let metadata_clock = metadata_clock.unwrap();
        assert!(clock.received_at >= metadata_clock.received_at);
        assert!(clock.at(clock.received_at) >= metadata_clock.at(clock.received_at));
    } else {
        assert_eq!(clock.sampled_at, 50_000);
    }
    done_tx.send(()).unwrap();
    worker.join().unwrap();
}
#[test]
fn readers_keep_the_installed_publication_while_the_next_is_built() {
    paused_wire_publication(None);
}

#[test]
fn hide_while_body_is_derived_commits_only_metadata() {
    paused_wire_publication(Some(false));
}

#[test]
fn hide_then_reveal_while_body_is_derived_requires_fresh_hydration() {
    paused_wire_publication(Some(true));
}

#[test]
fn second_hide_reveal_fences_full_hydration_derived_from_metadata() {
    use crate::chat::{Item, ItemContent, Role};
    let text = |body: &str| {
        Arc::new(Item {
            id: "live".into(),
            role: Role::Assistant,
            started_at: None,
            at: None,
            content: ItemContent::Text {
                text: body.into(),
                thinking: false,
                phase: Default::default(),
            },
        })
    };
    let card = omp_card(None, None);
    let (client, mut server) = UnixStream::pair().unwrap();
    let (first_read_tx, first_read_rx) = std::sync::mpsc::channel();
    let (send_full_tx, send_full_rx) = std::sync::mpsc::channel();
    let (fresh_read_tx, fresh_read_rx) = std::sync::mpsc::channel();
    let (hydrate_tx, hydrate_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("live");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("expected start")
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        sampled_at: Some(1_000),
                        items: vec![text("initial")],
                        ..Default::default()
                    },
                },
            },
        );
        // The first reveal requests a full body from nonresident metadata.
        loop {
            let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            match request.request {
                ClientRequest::ChatVisibility { visible: true, .. } => {
                    respond(
                        &mut codec,
                        &mut server,
                        None,
                        ServerMessage::ChatChanged { chat_id },
                    );
                }
                ClientRequest::ChatVisibility { visible: false, .. } => {}
                ClientRequest::ChatRead {
                    after_generation, ..
                } => {
                    assert_eq!(after_generation, None);
                    first_read_tx.send(()).unwrap();
                    send_full_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    respond(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::ChatSnapshot {
                                chat_id,
                                snapshot: Some(Snapshot {
                                    generation: 2,
                                    sampled_at: Some(50_000),
                                    items: vec![text("stale pre-hide body")],
                                    ..Default::default()
                                }),
                            },
                        },
                    );
                    break;
                }
                other => panic!("unexpected first hydration request: {other:?}"),
            }
        }
        loop {
            let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            match request.request {
                ClientRequest::ChatVisibility { visible: true, .. } => {
                    respond(
                        &mut codec,
                        &mut server,
                        None,
                        ServerMessage::ChatChanged { chat_id },
                    );
                }
                ClientRequest::ChatVisibility { visible: false, .. } => {}
                ClientRequest::ChatRead {
                    after_generation, ..
                } => {
                    assert_eq!(
                        after_generation, None,
                        "second hide/show must invalidate the full proposal even when metadata identity is unchanged"
                    );
                    fresh_read_tx.send(()).unwrap();
                    hydrate_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    respond(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerMessage::Response {
                            response: ServerResponse::ChatSnapshot {
                                chat_id,
                                snapshot: Some(Snapshot {
                                    generation: 2,
                                    sampled_at: Some(60_000),
                                    items: vec![text("fresh authorized body")],
                                    ..Default::default()
                                }),
                            },
                        },
                    );
                    break;
                }
                other => panic!("unexpected fresh hydration request: {other:?}"),
            }
        }
        done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        card,
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    let old = handle.snapshot();
    handle.set_visible(false).unwrap();
    assert!(handle.resident_snapshot_with_clock().is_none());
    handle.set_visible(true).unwrap();
    first_read_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    REPLACEMENT_GATES.lock().unwrap().insert(
        Arc::as_ptr(&handle.inner.publication) as usize,
        (paused_tx, resume_rx),
    );
    send_full_tx.send(()).unwrap();
    paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let metadata = handle.inner.publication.current.load_full();
    assert!(!metadata.resident && metadata.hidden.is_none());
    // This is the ABA case: second hide/show changes only body policy,
    // retaining the identical nonresident Publication pointer.
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let hidden = handle.clone();
    let hiding = thread::spawn(move || {
        hidden.set_visible(false).unwrap();
        hidden.set_visible(true).unwrap();
        finished_tx.send(()).unwrap();
    });
    finished_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("visibility must not wait for full hydration derivation");
    hiding.join().unwrap();
    assert!(Arc::ptr_eq(
        &metadata,
        &handle.inner.publication.current.load_full()
    ));
    assert!(handle.resident_snapshot_with_clock().is_none());
    assert_eq!(handle.snapshot_with_clock().1.unwrap().sampled_at, 1_000);
    resume_tx.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while handle.snapshot().generation != 2 {
        assert!(
            Instant::now() < until,
            "full response proposal did not commit"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let fallback = handle.inner.publication.current.load_full();
    assert!(
        !fallback.resident,
        "a second hide/show must reject the pre-hide full hydration proposal"
    );
    assert_eq!(fallback.snapshot.generation, 2);
    assert_eq!(fallback.clock.unwrap().sampled_at, 50_000);
    assert_eq!(fallback.snapshot.transcript_bytes(), 0);
    assert!(fallback.lineage.is_empty());
    fresh_read_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        handle.resident_snapshot_with_clock().is_none(),
        "pre-hide full response was never admitted"
    );
    hydrate_tx.send(()).unwrap();
    while handle.resident_snapshot_with_clock().is_none() {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let (snapshot, clock) = handle.snapshot_with_clock();
    assert_eq!(snapshot.generation, 2);
    assert_eq!(clock.unwrap().sampled_at, 60_000);
    assert!(
        matches!(&snapshot.items[0].content, ItemContent::Text { text, .. } if text == "fresh authorized body")
    );
    assert!(!handle.known_append(&old.items[0], &snapshot.items[0]));
    done_tx.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn wire_updates_share_retained_items_and_request_full_resync_on_invalid_patch() {
    use crate::chat::{
        Item, ItemContent, Role,
        presentation::{ItemChange, Presentation},
    };
    let text = |id: &str, body: &str| Item {
        id: id.into(),
        role: Role::Assistant,
        started_at: None,
        at: None,
        content: ItemContent::Text {
            text: body.into(),
            thinking: false,
            phase: Default::default(),
        },
    };
    let initial = Snapshot {
        sampled_at: Some(1000),
        generation: 1,
        items: vec![
            Arc::new(text("fixed", &"x".repeat(128 * 1024))),
            Arc::new(text("live", "hello")),
        ],
        ..Default::default()
    };
    let update = Presentation {
        file_changes_unchanged: false,
        base_generation: 1,
        metadata: Snapshot {
            sampled_at: Some(2000),
            generation: 2,
            ..Default::default()
        },
        order: vec!["fixed".into(), "live".into()],
        changes: vec![ItemChange::between(
            Some(&initial.items[1]),
            &text("live", "hello tail"),
        )],
        children: vec![],
    };
    let full = Snapshot {
        generation: 4,
        items: vec![Arc::new(text("live", "resynchronized"))],
        ..Default::default()
    };
    let (client, mut server) = UnixStream::pair().unwrap();
    let (advance_tx, advance_rx) = std::sync::mpsc::channel();
    let (resync_tx, resync_rx) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("live");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("expected new chat")
        };
        let chat_id = session.id;
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: initial,
                },
            },
        );
        let visible: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            visible.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::Response {
                response: ServerResponse::ChatUpdate { chat_id, update },
            },
        );
        advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let malformed = Presentation {
            file_changes_unchanged: false,
            base_generation: 2,
            metadata: Snapshot {
                sampled_at: Some(999_999),
                generation: 3,
                subagents: vec![super::super::Subagent {
                    model: None,
                    waiting: false,
                    detail: String::new(),
                    id: "missing-child-patch".into(),
                    kind: "review".into(),
                    description: String::new(),
                    status: super::super::ToolStatus::Running,
                    background: false,
                    items: vec![],
                }],
                ..Default::default()
            },
            order: vec!["fixed".into(), "live".into()],
            changes: vec![ItemChange::between(
                Some(&text("live", "hello tail")),
                &text("live", "hello tail corrupt"),
            )],
            // Parent work is valid, then child validation rejects the
            // entire publication; no partial parent or clock may escape.
            children: vec![],
        };
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::Response {
                response: ServerResponse::ChatUpdate {
                    chat_id,
                    update: malformed,
                },
            },
        );
        let resync: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(
            matches!(
                resync.request,
                ClientRequest::ChatRead {
                    after_generation: None,
                    ..
                }
            ),
            "invalid patch must request an unconditional snapshot"
        );
        resync_tx.send(()).unwrap();
        advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(resync.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatSnapshot {
                    chat_id,
                    snapshot: Some(full),
                },
            },
        );
        advance_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .unwrap();
    let retained = handle.snapshot();
    handle.set_visible(true).unwrap();
    while handle.snapshot().generation != 2 {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let updated = handle.snapshot();
    let clock = handle.snapshot_with_clock().1.unwrap();
    assert!(Arc::ptr_eq(&retained.items[0], &updated.items[0]));
    assert!(
        matches!(&retained.items[1].content, ItemContent::Text { text, .. } if text == "hello")
    );
    assert!(
        matches!(&updated.items[1].content, ItemContent::Text { text, .. } if text == "hello tail")
    );
    advance_tx.send(()).unwrap();
    resync_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (unchanged, unchanged_clock) = handle.snapshot_with_clock();
    assert!(
        Arc::ptr_eq(&updated, &unchanged),
        "rejected update must preserve installed publication identity"
    );
    assert_eq!(unchanged.generation, 2);
    assert_eq!(unchanged_clock.unwrap().sampled_at, clock.sampled_at);
    assert_eq!(unchanged_clock.unwrap().received_at, clock.received_at);
    advance_tx.send(()).unwrap();
    while handle.snapshot().generation != 4 {
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert!(
        matches!(&handle.snapshot().items[0].content, ItemContent::Text { text, .. } if text == "resynchronized")
    );
    advance_tx.send(()).unwrap();
    worker.join().unwrap();
}

fn text_copy_source(token: u64, bytes: u64) -> super::super::TextCopySource {
    super::super::TextCopySource {
        cache: uuid::Uuid::new_v4(),
        scope: super::super::TextCopyScope::Subagent { id: "child".into() },
        token,
        revision: 7,
        bytes,
    }
}

#[test]
fn text_copy_pages_require_exact_identity_contiguous_bytes_and_completion() {
    let source = text_copy_source(1, 6);
    let first = super::super::TextCopyPage {
        source: source.clone(),
        offset: 0,
        text: "猫".into(),
        done: false,
    };
    let offset = text_copy_page_end(&source, 0, &first).unwrap();
    assert_eq!(offset, 3);
    let last = super::super::TextCopyPage {
        source: source.clone(),
        offset: 3,
        text: "犬".into(),
        done: true,
    };
    let mut bad_pages = vec![first]; // Duplicate offset.
    let mut changed = last.clone();
    changed.offset = 4;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.source.cache = uuid::Uuid::new_v4();
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.source.scope = super::super::TextCopyScope::Conversation;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.source.token += 1;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.source.revision += 1;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.source.bytes += 1;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.done = false;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.text.clear();
    changed.done = false;
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.text = "longer".into();
    bad_pages.push(changed);
    let mut changed = last.clone();
    changed.text = "x".into();
    bad_pages.push(changed);
    for page in bad_pages {
        assert!(text_copy_page_end(&source, offset, &page).is_err());
    }
    assert_eq!(text_copy_page_end(&source, offset, &last).unwrap(), 6);

    let large = text_copy_source(2, (super::super::TEXT_COPY_PAGE_BYTES + 1) as u64);
    assert!(
        text_copy_page_end(
            &large,
            0,
            &super::super::TextCopyPage {
                source: large.clone(),
                offset: 0,
                text: "x".repeat(super::super::TEXT_COPY_PAGE_BYTES + 1),
                done: true,
            }
        )
        .is_err()
    );
    let empty = text_copy_source(3, 0);
    text_copy_page_end(
        &empty,
        0,
        &super::super::TextCopyPage {
            source: empty.clone(),
            offset: 0,
            text: String::new(),
            done: true,
        },
    )
    .unwrap();
    assert!(text_copy_remaining(Instant::now()).is_err());
}

#[test]
fn a_conversation_prefix_can_visit_pages_over_the_clipboard_limit_and_cancel() {
    use super::super::{TEXT_COPY_LIMIT_BYTES, TextCopyPage, TextCopyScope};

    let source = super::super::TextCopySource {
        scope: TextCopyScope::Conversation,
        ..text_copy_source(1, TEXT_COPY_LIMIT_BYTES as u64 + 1)
    };
    let (client, mut server) = UnixStream::pair().unwrap();
    let (finished, finish) = crossbeam_channel::bounded(1);
    let expected = source.clone();
    let worker = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("start expected");
        };
        let chat_id = session.id;
        handoff_reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            },
        );
        for (start, text) in [(0, "猫"), (3, "犬")] {
            let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let ClientRequest::ChatCommand {
                chat_id: requested_chat,
                command: Command::ReadTextCopy { source, offset },
            } = request.request
            else {
                panic!("prefix page expected");
            };
            assert_eq!(requested_chat, chat_id);
            assert_eq!(source, expected);
            assert_eq!(offset, start);
            handoff_reply(
                &mut server,
                &mut codec,
                Some(request.request_id),
                &handoff_proof(),
                ServerMessage::Response {
                    response: ServerResponse::ChatTextCopy {
                        chat_id,
                        page: TextCopyPage {
                            source,
                            offset,
                            text: text.into(),
                            done: false,
                        },
                    },
                },
            );
        }
        finish.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .unwrap();
    assert!(
        client
            .copy_text(source.clone())
            .unwrap_err()
            .contains("limit")
    );
    let mut visited = String::new();
    let result = client.visit_conversation_text_pages(source, |page| {
        visited.push_str(page);
        visited.len() < 6
    });
    assert_eq!(result, Err("Text copy read cancelled".into()));
    assert_eq!(visited, "猫犬");
    assert!(client.inner.text_copy_pending.lock().unwrap().is_empty());
    assert_eq!(client.inner.text_copies.load(Ordering::Acquire), 0);
    finished.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn text_copy_replies_refuse_other_chat_and_other_response_types() {
    let chat_id = TerminalId::new();
    let source = text_copy_source(1, 0);
    let message = ServerMessage::Response {
        response: ServerResponse::ChatTextCopy {
            chat_id: TerminalId::new(),
            page: super::super::TextCopyPage {
                source,
                offset: 0,
                text: String::new(),
                done: true,
            },
        },
    };
    assert!(text_copy_response(chat_id, message).is_err());
    assert!(
        text_copy_response(
            chat_id,
            ServerMessage::Response {
                response: ServerResponse::Accepted
            }
        )
        .is_err()
    );
}

#[test]
fn requests_parked_before_reply_admission_fail_after_the_reader_drains() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        finding_handshake(&mut server, &mut codec, true);
        let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = request.request else {
            panic!("expected chat attachment");
        };
        handoff_reply(
            &mut server,
            &mut codec,
            Some(request.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            },
        );
        server
    });
    let (drained, disconnect) = crossbeam_channel::bounded(1);
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            if matches!(wake, Wake::Disconnected(_)) {
                drained.send(()).unwrap();
            }
        },
    )
    .unwrap();
    let server = peer.join().unwrap();

    let requests = [
        (
            (|client: &ClientHandle| client.send(Command::Interrupt))
                as fn(&ClientHandle) -> Result<(), String>,
            "Chat is disconnected; exact reattachment is required",
        ),
        (
            |client| {
                client
                    .file_changes(Command::LoadFileChanges {
                        request_id: 1,
                        after: None,
                    })
                    .map(|_| ())
            },
            "Chat is disconnected; retained file pages remain readable",
        ),
        (
            |client| client.copy_text(text_copy_source(1, 100)).map(|_| ()),
            "Chat is disconnected; text copy is unavailable",
        ),
        (
            |client| client.ask_find(&find_request(client)).map(|_| ()),
            "Chat is disconnected; its earlier messages can't be searched",
        ),
    ];
    let timeout = Duration::from_secs(5);
    let (paused, parked) = crossbeam_channel::bounded(requests.len());
    let (resume, ready) = crossbeam_channel::bounded(requests.len());
    let callers = requests.map(|(request, expected)| {
        let client = client.clone();
        let (paused, ready) = (paused.clone(), ready.clone());
        let (finished, result) = crossbeam_channel::bounded(1);
        let caller = thread::spawn(move || {
            REPLY_ADMISSION_GATE.with(|gate| gate.set(Some((paused, ready))));
            let _ = finished.send(request(&client));
        });
        (caller, result, expected)
    });
    for _ in &callers {
        parked
            .recv_timeout(timeout)
            .expect("caller reached admission");
    }
    // EOF ends the reader while the socket could still accept request writes.
    server.shutdown(Shutdown::Write).unwrap();
    disconnect
        .recv_timeout(timeout)
        .expect("reader drained replies");

    // Hold the writer to prove callers return at admission, before attempting IO.
    let writer = client.inner.wire.lock().unwrap();
    for _ in &callers {
        resume.send(()).unwrap();
    }
    let deadline = Instant::now() + timeout;
    let results = callers
        .map(|(caller, result, expected)| (caller, result.recv_deadline(deadline), expected));
    // Release any caller that regresses into writing so the test can join it.
    server.shutdown(Shutdown::Read).unwrap();
    drop(writer);
    for (caller, result, expected) in results {
        caller.join().unwrap();
        assert_eq!(result.expect(expected), Err(expected.to_string()));
    }
    assert!(client.inner.pending.lock().unwrap().is_empty());
    assert!(client.inner.file_pending.lock().unwrap().is_empty());
    assert!(client.inner.text_copy_pending.lock().unwrap().is_empty());
    assert!(client.inner.find_pending.lock().unwrap().is_empty());
}

fn find_request(client: &ClientHandle) -> crate::chat::find::Request {
    crate::chat::find::Request {
        chat: client.inner.session.id,
        query: "linker".into(),
        from: crate::chat::find::Start::Newest,
        directory: "/project".into(),
        home: None,
        retry: false,
        known: None,
        words: false,
        message: None,
    }
}

/// Shakes hands as a daemon that finds text and takes a Stop for one turn or
/// one command, or as one that predates them all.
fn finding_handshake(server: &mut UnixStream, codec: &mut FrameCodec, finds: bool) {
    use ipc::capabilities::Hello;
    use ipc::named::{ChatFind, ChatResumesAfterStop, ChatStop, ChatTaskStop, ResolveExistingChat};

    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let connect = codec
        .read_decoding(server, Hello::<ClientEnvelope>::decode)
        .unwrap()
        .unwrap();
    let offered = connect.capabilities.unwrap().unwrap();
    assert!(offered.contains(ChatFind::CAPABILITY));
    assert!(offered.contains(ChatStop::CAPABILITY));
    assert!(offered.contains(ChatTaskStop::CAPABILITY));
    assert!(offered.contains(ChatResumesAfterStop::CAPABILITY));
    assert!(offered.contains(ipc::capabilities::Capability::DaemonLeaving));
    assert!(offered.contains(ipc::named::ChatBranchBefore::CAPABILITY));
    let mut answered = Capabilities::only(ResolveExistingChat::CAPABILITY);
    if finds {
        answered = answered
            .with(ChatFind::CAPABILITY)
            .with(ChatStop::CAPABILITY)
            .with(ChatTaskStop::CAPABILITY)
            .with(ChatResumesAfterStop::CAPABILITY)
            .with(ipc::named::ChatBranchBefore::CAPABILITY);
    }
    ipc::write_frame(
        server,
        &answered.with_frame(ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(connect.envelope.request_id),
            proof: handoff_proof(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: handoff_proof(),
                    resumed: Vec::new(),
                },
            },
        }),
    )
    .unwrap();
}

/// A chat attached to a daemon that finds text, or to one that predates it.
/// `serve` goes on as the daemon once the chat is attached.
fn attached_for_find(
    finds: bool,
    serve: impl FnOnce(&mut UnixStream, &mut FrameCodec) + Send + 'static,
) -> (ClientHandle, thread::JoinHandle<()>) {
    let (client, mut server) = UnixStream::pair().unwrap();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        finding_handshake(&mut server, &mut codec, finds);
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("start expected");
        };
        handoff_reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            },
        );
        serve(&mut server, &mut codec);
    });
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .unwrap();
    (client, peer)
}

/// A bot's run that ends while nobody looks leaves its chat to its transcript.
#[test]
fn a_chat_the_daemon_let_go_of_ends_its_connection_when_it_is_shown() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        finding_handshake(&mut server, &mut codec, false);
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("start expected");
        };
        handoff_reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            },
        );
        let shown: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        handoff_reply(
            &mut server,
            &mut codec,
            Some(shown.request_id),
            &handoff_proof(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                crate::chat::failure::NOT_HOSTED,
                false,
            )),
        );
        // The refusal ends the connection, not the socket's end.
        let _ = finished.recv();
    });
    let (wakes, woken) = std::sync::mpsc::channel();
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            let _ = wakes.send(wake);
        },
    )
    .unwrap();
    client.set_interest(true, true).unwrap();
    let why = loop {
        if let Wake::Disconnected(why) = woken.recv_timeout(Duration::from_secs(5)).unwrap() {
            break why;
        }
    };
    assert_eq!(why, crate::chat::failure::NOT_HOSTED);
    assert!(!client.is_connected());
    drop(done);
    peer.join().unwrap();
}

#[test]
fn a_message_too_large_to_send_is_refused_and_the_chat_goes_on() {
    use crate::chat::{PromptMode, failure::delivery::OVERSIZED_INPUT};

    let (client, peer) = attached_for_find(false, |server, codec| {
        // Nothing of the large one came before it.
        let next: ClientEnvelope = codec.read(server).unwrap().unwrap();
        assert!(matches!(&next.request, ClientRequest::ChatCommand {
            command: Command::Prompt { text, .. }, ..
        } if text == "shorter"));
        handoff_reply(
            server,
            codec,
            Some(next.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
    });
    let send = |text: String| {
        client.send(Command::Prompt {
            text,
            attachments: vec![],
            mode: PromptMode::Send,
        })
    };
    let refused = send("x".repeat(ipc::MAX_CLIENT_FRAME_BYTES));
    assert_eq!(refused.unwrap_err(), OVERSIZED_INPUT);
    assert!(client.is_connected());
    send("shorter".into()).unwrap();
    peer.join().unwrap();
}

#[test]
fn find_is_answered_on_the_chats_own_connection() {
    use crate::chat::find::{Earlier, Found, Place};
    use ipc::named::{ChatFind, ChatFindReply, Frame, NamedEnvelope};

    let found = Found {
        matches: Vec::new(),
        start: 9,
        end: 0,
        next: Place {
            item: 1,
            ..Place::default()
        },
        known: None,
        newest: None,
        since: None,
        done: true,
        earlier: Earlier::None,
        words: false,
    };
    let answer = found.clone();
    let (client, peer) = attached_for_find(true, move |server, codec| {
        let mut ask = || {
            let Some(Frame::Named(frame)) = codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a named request expected");
            };
            assert_eq!(frame.capability(), Some(ChatFind::CAPABILITY));
            assert_eq!(
                frame.decode_payload::<ChatFind>().unwrap().0.query,
                "linker"
            );
            frame.request_id
        };
        let (first, second) = (ask(), ask());
        let reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            first,
            handoff_proof(),
            ChatFind::CAPABILITY,
            ChatFindReply(Some(answer)),
        )
        .unwrap();
        ipc::write_frame(server, &reply.wire()).unwrap();
        handoff_reply(
            server,
            codec,
            Some(second),
            &handoff_proof(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                "The transcript could not be read",
                false,
            )),
        );
    });
    let request = find_request(&client);
    let first = client.ask_find(&request).unwrap().unwrap();
    let second = client.ask_find(&request).unwrap().unwrap();
    assert_eq!(first.wait(FIND_TIMEOUT), Ok(Some(found)));
    assert_eq!(
        second.wait(FIND_TIMEOUT),
        Err("The transcript could not be read".to_owned())
    );
    assert!(client.inner.find_pending.lock().unwrap().is_empty());
    peer.join().unwrap();
}

#[test]
fn a_search_asked_before_the_daemon_hears_the_chat_is_shown_goes_out_behind_that() {
    use ipc::named::{ChatFind, Frame};

    let (client, peer) = attached_for_find(true, |server, codec| {
        let mut next = || {
            codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .expect("a request")
        };
        // The frame that shows the chat comes first, and the search once.
        let Frame::Baseline(shown) = next() else {
            panic!("the daemon would refuse a search of a hidden chat");
        };
        assert!(matches!(
            shown.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        let find = loop {
            match next() {
                Frame::Named(find) => break find,
                Frame::Baseline(read) => {
                    assert!(matches!(read.request, ClientRequest::ChatRead { .. }));
                }
            }
        };
        assert_eq!(find.capability(), Some(ChatFind::CAPABILITY));
        handoff_reply(
            server,
            codec,
            Some(find.request_id),
            &handoff_proof(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                "The transcript could not be read",
                false,
            )),
        );
    });
    // The window shows the chat while its worker has yet to say so.
    client.inner.visible.store(true, Ordering::Release);
    let asked = client.ask_find(&find_request(&client)).unwrap().unwrap();
    assert_eq!(client.inner.wire.lock().unwrap().waiting_finds.len(), 1);
    transmit(
        &client.inner.wire,
        &client.inner.proof,
        client.inner.next.fetch_add(1, Ordering::Relaxed),
        ClientRequest::ChatVisibility {
            chat_id: client.inner.id,
            visible: true,
        },
    )
    .unwrap();
    assert_eq!(
        asked.wait(FIND_TIMEOUT),
        Err("The transcript could not be read".to_owned())
    );
    assert!(client.inner.wire.lock().unwrap().waiting_finds.is_empty());
    peer.join().unwrap();
}

/// A search that waits for the chat to be shown ends when the chat is hidden
/// instead, or nobody waits for it, and is never sent.
#[test]
fn a_search_that_waits_ends_with_the_chat_hidden_or_nobody_waiting() {
    let (client, peer) = attached_for_find(true, |server, codec| {
        while let Ok(Some(frame)) =
            codec.read_decoding(server, ipc::named::Frame::<ClientEnvelope>::decode)
        {
            assert!(
                matches!(frame, ipc::named::Frame::Baseline(_)),
                "no search is sent"
            );
        }
    });
    let waiting = || client.inner.wire.lock().unwrap().waiting_finds.len();
    let show = |visible: bool| {
        transmit(
            &client.inner.wire,
            &client.inner.proof,
            client.inner.next.fetch_add(1, Ordering::Relaxed),
            ClientRequest::ChatVisibility {
                chat_id: client.inner.id,
                visible,
            },
        )
        .unwrap();
    };
    client.inner.visible.store(true, Ordering::Release);
    let request = find_request(&client);

    let asked = client.ask_find(&request).unwrap().unwrap();
    assert_eq!(waiting(), 1);
    show(false);
    assert_eq!(waiting(), 0);
    let ended = asked.answer.try_recv().expect("it ends at once");
    assert!(ended.is_err());
    drop(asked);

    let asked = client.ask_find(&request).unwrap().unwrap();
    assert_eq!(waiting(), 1);
    drop(asked);
    assert_eq!(waiting(), 0);
    assert!(client.inner.find_pending.lock().unwrap().is_empty());
    show(true);

    drop(client);
    peer.join().unwrap();
}

#[test]
fn an_older_daemon_is_not_asked_to_find() {
    let (stop, stopped) = crossbeam_channel::bounded::<()>(1);
    let (client, peer) = attached_for_find(false, move |_, _| {
        let _ = stopped.recv_timeout(Duration::from_secs(5));
    });
    assert!(client.find(&find_request(&client)).unwrap().is_none());
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_stop_says_what_was_on_screen() {
    use ipc::named::{ChatStop, ChatStopReply, Frame, NamedEnvelope};

    let (client, peer) = attached_for_find(true, move |server, codec| {
        let ask = |server: &mut UnixStream, codec: &mut FrameCodec| {
            let Some(Frame::Named(frame)) = codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a named request expected");
            };
            assert_eq!(frame.capability(), Some(ChatStop::CAPABILITY));
            (
                frame.request_id,
                frame.decode_payload::<ChatStop>().unwrap().seen,
            )
        };
        for (shown, late) in [(6, false), (7, true)] {
            let (taken, seen) = ask(server, codec);
            assert_eq!(seen, shown);
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                taken,
                handoff_proof(),
                ChatStop::CAPABILITY,
                ChatStopReply { late },
            )
            .unwrap();
            ipc::write_frame(server, &reply.wire()).unwrap();
        }
        let (refused, seen) = ask(server, codec);
        assert_eq!(seen, 8);
        handoff_reply(
            server,
            codec,
            Some(refused),
            &handoff_proof(),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                "The agent can't be stopped",
                false,
            )),
        );
    });
    assert_eq!(client.stop_from(client.place(), 6), Ok(false));
    assert_eq!(client.stop_from(client.place(), 7), Ok(true));
    let refused = client.stop_from(client.place(), 8).unwrap_err();
    assert_eq!(refused.failure.message, "The agent can't be stopped");
    assert_eq!(refused.fate, Fate::Settled);
    assert!(client.inner.pending.lock().unwrap().is_empty());
    peer.join().unwrap();
}

#[test]
fn stopping_one_command_says_how_it_went() {
    use crate::chat::TaskStop;
    use ipc::named::{ChatTaskStop, ChatTaskStopReply, Frame, NamedEnvelope};

    let (client, peer) = attached_for_find(true, move |server, codec| {
        let refused = TaskStop::Refused("It's no longer running".into());
        for (item, reply) in [
            (None, ChatTaskStopReply::Able(true)),
            (Some("server"), ChatTaskStopReply::Stop(TaskStop::Taken)),
            (Some("tests"), ChatTaskStopReply::Stop(refused)),
            (Some("lost"), ChatTaskStopReply::Stop(TaskStop::Unanswered)),
        ] {
            let Some(Frame::Named(frame)) = codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a named request expected");
            };
            assert_eq!(frame.capability(), Some(ChatTaskStop::CAPABILITY));
            let id = frame.request_id;
            let asked = frame.decode_payload::<ChatTaskStop>().unwrap();
            assert_eq!(asked.item.as_deref(), item);
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                id,
                handoff_proof(),
                ChatTaskStop::CAPABILITY,
                reply,
            )
            .unwrap();
            ipc::write_frame(server, &reply.wire()).unwrap();
        }
    });
    assert!(!client.stops_tasks(), "nobody has asked");
    assert!(client.should_ask_stops_tasks());
    assert!(!client.should_ask_stops_tasks(), "it is being asked");
    client.ask_stops_tasks();
    assert!(client.stops_tasks());
    assert!(!client.should_ask_stops_tasks(), "it is known");
    assert_eq!(client.stop_task("server".into()), TaskStop::Taken);
    assert_eq!(
        client.stop_task("tests".into()),
        TaskStop::Refused("It's no longer running".into())
    );
    assert_eq!(client.stop_task("lost".into()), TaskStop::Unanswered);
    peer.join().unwrap();
    // The daemon hung up with the request in flight, or before it.
    assert_ne!(client.stop_task("server".into()), TaskStop::Taken);
    assert!(client.inner.pending.lock().unwrap().is_empty());
}

#[test]
fn only_a_daemon_that_can_tell_is_asked_whether_a_stopped_chat_resumes() {
    use ipc::named::{ChatResumesAfterStop, ChatResumesAfterStopReply, Frame, NamedEnvelope};

    let (older, peer) = attached_for_find(false, |_, _| {});
    assert!(!older.tells_resumes_after_stop());
    assert_eq!(older.resumes_after_stop(), None);
    peer.join().unwrap();

    let (client, peer) = attached_for_find(true, move |server, codec| {
        for resumes in [true, false] {
            let Some(Frame::Named(frame)) = codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a named request expected");
            };
            assert_eq!(frame.capability(), Some(ChatResumesAfterStop::CAPABILITY));
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                frame.request_id,
                handoff_proof(),
                ChatResumesAfterStop::CAPABILITY,
                ChatResumesAfterStopReply { resumes },
            )
            .unwrap();
            ipc::write_frame(server, &reply.wire()).unwrap();
        }
    });
    // Asked again after each stop: a chat that stops twice can differ.
    assert_eq!(client.resumes_after_stop(), Some(true));
    assert_eq!(client.resumes_after_stop(), Some(false));
    peer.join().unwrap();
    // The daemon hung up, so nothing says.
    assert_eq!(client.resumes_after_stop(), None);
}

#[test]
fn branching_before_a_message_says_how_it_went() {
    use crate::chat::BranchedBefore;
    use ipc::named::{
        BranchAsk, BranchPlace, ChatBranchBefore, ChatBranchBeforeReply, Frame, NamedEnvelope,
    };

    // An older daemon knows no such request, and its chats don't offer it.
    let (older, peer) = attached_for_find(false, |_, _| {});
    assert!(!older.branches_before());
    assert!(!older.should_ask_branches_before());
    for outcome in [
        older.branch_first(),
        older.branch_before("a:0".into(), "Name".into()),
    ] {
        assert_eq!(
            outcome,
            BranchedBefore::Refused(crate::chat::BRANCHES_ELSEWHERE.into())
        );
    }
    peer.join().unwrap();

    let made = || BranchedBefore::Made {
        chat: "copy".into(),
        mode: "plan".into(),
    };
    let (client, peer) = attached_for_find(true, move |server, codec| {
        let refused = BranchedBefore::Refused("Not saved".into());
        let before = |item: &str| {
            BranchAsk::Before(BranchPlace {
                item: item.into(),
                name: "Name".into(),
            })
        };
        let new = BranchedBefore::New("plan".into());
        for (ask, reply) in [
            (BranchAsk::Able, ChatBranchBeforeReply::Able(true)),
            (before("a:0"), ChatBranchBeforeReply::Branched(made())),
            (before("b:0"), ChatBranchBeforeReply::Branched(refused)),
            (BranchAsk::First, ChatBranchBeforeReply::Branched(new)),
        ] {
            let Some(Frame::Named(frame)) = codec
                .read_decoding(server, Frame::<ClientEnvelope>::decode)
                .unwrap()
            else {
                panic!("a named request expected");
            };
            assert_eq!(frame.capability(), Some(ChatBranchBefore::CAPABILITY));
            let id = frame.request_id;
            let asked = frame.decode_payload::<ChatBranchBefore>().unwrap();
            assert_eq!(asked.ask, ask);
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                id,
                handoff_proof(),
                ChatBranchBefore::CAPABILITY,
                reply,
            )
            .unwrap();
            ipc::write_frame(server, &reply.wire()).unwrap();
        }
    });
    assert!(client.branches_before(), "nothing says that it can't");
    assert!(client.should_ask_branches_before());
    assert!(!client.should_ask_branches_before(), "it is being asked");
    client.ask_branches_before();
    assert!(client.branches_before());
    assert_eq!(client.branch_before("a:0".into(), "Name".into()), made());
    assert_eq!(
        client.branch_before("b:0".into(), "Name".into()),
        BranchedBefore::Refused("Not saved".into())
    );
    assert_eq!(client.branch_first(), BranchedBefore::New("plan".into()));
    peer.join().unwrap();
    // The daemon hung up, so nobody can say that it was made.
    assert!(!matches!(
        client.branch_before("a:0".into(), "Name".into()),
        BranchedBefore::Made { .. }
    ));
    assert!(client.inner.pending.lock().unwrap().is_empty());
}

#[test]
fn an_older_daemon_is_never_asked_to_stop_one_command() {
    let (client, peer) = attached_for_find(false, |_, _| {});
    assert!(!client.should_ask_branches_before());
    assert!(!client.branches_before());
    assert!(!client.should_ask_stops_tasks());
    assert!(!client.stops_tasks());
    peer.join().unwrap();
}

#[test]
fn an_older_daemon_is_sent_the_plain_stop() {
    let (client, peer) = attached_for_find(false, move |server, codec| {
        let request: ClientEnvelope = codec.read(server).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::ChatCommand {
                command: Command::Interrupt,
                ..
            }
        ));
        handoff_reply(
            server,
            codec,
            Some(request.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
    });
    assert_eq!(client.stop_from(client.place(), 7), Ok(false));
    peer.join().unwrap();
}

/// How a scripted daemon ends a connection.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ending {
    /// It says that it hasn't taken what it hasn't answered.
    Leaving,
    /// It says that it ends, and no more.
    ShuttingDown,
    WithoutAWord,
}

impl Ending {
    const ALL: [Self; 3] = [Self::Leaving, Self::ShuttingDown, Self::WithoutAWord];

    fn say(self, server: &mut UnixStream, codec: &mut FrameCodec) {
        match self {
            Self::Leaving => {
                let word =
                    ipc::named::Leaving::envelope(PROTOCOL_VERSION, handoff_proof()).unwrap();
                ipc::write_frame(server, &word.wire()).unwrap();
            }
            Self::ShuttingDown => handoff_reply(
                server,
                codec,
                None,
                &handoff_proof(),
                ServerMessage::HostShuttingDown,
            ),
            Self::WithoutAWord => {}
        }
    }

    /// What it leaves known of a command that it was sent and didn't answer.
    fn fate(self) -> Fate {
        match self {
            Self::Leaving => Fate::NotTaken,
            Self::ShuttingDown | Self::WithoutAWord => Fate::Unknown,
        }
    }
}

type Give = fn(&ClientHandle) -> Result<(), CommandFailure>;

fn prompt() -> Command {
    Command::Prompt {
        text: "go on".into(),
        attachments: Vec::new(),
        mode: crate::chat::PromptMode::Send,
    }
}

/// A prompt, an answer, a Stop and a choice, as a window gives them.
const GIVEN: [Give; 4] = [
    |client| {
        client.send_from(
            client.place(),
            prompt(),
            Some(crate::chat::DeliveryKey::new_v4()),
        )
    },
    |client| {
        let answer = Command::Answer {
            request_id: "question".into(),
            action: "accept".into(),
            answers: Vec::new(),
        };
        client.send_from(
            client.place(),
            answer,
            Some(crate::chat::DeliveryKey::new_v4()),
        )
    },
    |client| client.stop_from(client.place(), 7).map(|_| ()),
    |client| {
        let choice = Command::SetModel {
            model: "model".into(),
            reasoning: None,
        };
        client.send_from(client.place(), choice, None)
    },
];

fn await_request(server: &UnixStream) {
    use std::os::fd::AsFd as _;
    let until = Instant::now() + Duration::from_secs(5);
    assert!(
        crate::descriptor::wait_for_activity(server.as_fd(), libc::POLLIN, Some(until)).unwrap()
    );
}

#[test]
fn only_a_leaving_daemon_proves_that_it_took_no_command() {
    for (given, ending, reads) in GIVEN
        .into_iter()
        .flat_map(|given| Ending::ALL.map(|ending| (given, ending)))
        .flat_map(|(given, ending)| [false, true].map(|reads| (given, ending, reads)))
    {
        let (client, peer) = attached_for_find(true, move |server, codec| {
            await_request(server);
            if reads {
                codec
                    .read_decoding(server, ipc::named::Frame::<ClientEnvelope>::decode)
                    .unwrap()
                    .unwrap();
            }
            ending.say(server, codec);
        });
        assert!(!client.daemon_left());
        let failed = given(&client).unwrap_err();
        assert_eq!(failed.fate, ending.fate(), "{ending:?}, read: {reads}");
        peer.join().unwrap();
        // One given to a connection that is gone goes nowhere.
        assert!(!client.is_connected());
        assert_eq!(given(&client).unwrap_err().fate, Fate::NotTaken);
        assert_eq!(client.daemon_left(), ending == Ending::Leaving);
    }
}

#[test]
fn an_answer_right_before_the_last_word_counts() {
    for ending in Ending::ALL {
        let (client, peer) = attached_for_find(true, move |server, codec| {
            let request: ClientEnvelope = codec.read(server).unwrap().unwrap();
            let accepted = ServerMessage::Response {
                response: ServerResponse::Accepted,
            };
            let taken = Some(request.request_id);
            handoff_reply(server, codec, taken, &handoff_proof(), accepted);
            ending.say(server, codec);
        });
        assert_eq!(GIVEN[0](&client), Ok(()), "{ending:?}");
        peer.join().unwrap();
    }
}

#[test]
fn a_command_that_did_not_arrive_whole_was_not_taken() {
    let (stop, stopped) = crossbeam_channel::bounded::<()>(1);
    let (closed, close) = crossbeam_channel::bounded(1);
    let (client, peer) = attached_for_find(true, move |server, _| {
        server.shutdown(Shutdown::Read).unwrap();
        closed.send(()).unwrap();
        stopped.recv().unwrap();
    });
    close.recv().unwrap();
    let failed = GIVEN[0](&client).unwrap_err();
    assert_eq!(failed.fate, Fate::NotTaken);
    stop.send(()).unwrap();
    peer.join().unwrap();
}

#[test]
fn a_refusal_to_ask_again_is_told_from_one_that_stands() {
    use crate::chat::failure::{SETTINGS_ON_THE_WAY, delivery};
    use ipc::{ProtocolError, ProtocolErrorCode::TerminalUnavailable};

    let refused = |message: &str, retryable| {
        CommandFailure::from(ProtocolError::new(TerminalUnavailable, message, retryable)).fate
    };
    assert_eq!(
        CommandFailure::from(ProtocolError::daemon_shutdown_committed()).fate,
        Fate::NotTaken
    );
    for message in [
        ipc::DAEMON_STOPPING,
        ipc::DAEMON_TAKING_OVER,
        delivery::HANDOVER_INPUT,
        delivery::RECONNECTING_INPUT,
        SETTINGS_ON_THE_WAY,
    ] {
        assert_eq!(refused(message, true), Fate::NotTaken, "{message}");
    }
    for message in [delivery::CLOSING_INPUT, delivery::LOST_DELIVERY_OUTCOME, ""] {
        assert_eq!(refused(message, true), Fate::Settled, "{message}");
    }
}

#[test]
fn text_copy_pending_requests_fail_on_disconnect_and_explicit_close() {
    for explicit_close in [false, true] {
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = host_proof("text-copy-cleanup-host");
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let respond =
                |codec: &mut FrameCodec, server: &mut UnixStream, request_id, response| {
                    codec
                        .write(
                            server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id,
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                };
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                Some(connect.request_id),
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            );
            let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let ClientRequest::ChatStart { session, .. } = start.request else {
                panic!("start expected")
            };
            let chat_id = session.id;
            respond(
                &mut codec,
                &mut server,
                Some(start.request_id),
                ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            );
            let copy: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert!(matches!(
                copy.request,
                ClientRequest::ChatCommand {
                    command: Command::ReadTextCopy { .. },
                    ..
                }
            ));
            if explicit_close {
                respond(
                    &mut codec,
                    &mut server,
                    None,
                    ServerResponse::ChatClosed {
                        chat_id,
                        snapshot: Snapshot {
                            exited: true,
                            ..Default::default()
                        },
                    },
                );
            }
            // EOF otherwise exercises the reader's disconnect drain.
        });
        let client = ClientHandle::connect_on(
            crate::device::registry().primary(),
            client,
            omp_card(None, None),
            Intent::Start,
            None,
            false,
            None,
            None,
            |_| {},
        )
        .unwrap();
        let error = client.copy_text(text_copy_source(1, 100)).unwrap_err();
        assert!(
            error.contains(if explicit_close {
                "explicitly closed"
            } else {
                "disconnected"
            }),
            "{error}"
        );
        assert!(client.inner.text_copy_pending.lock().unwrap().is_empty());
        assert_eq!(client.inner.text_copies.load(Ordering::Acquire), 0);
        worker.join().unwrap();
    }
}

#[test]
fn manually_retrying_text_copy_after_an_interrupted_page_starts_at_offset_zero() {
    use crate::chat::{TextCopyPage, failure::cache_read};

    let (client, mut server) = UnixStream::pair().unwrap();
    let source = text_copy_source(1, 6);
    let peer_source = source.clone();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let proof = handoff_proof();
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = start.request else {
            panic!("expected chat attachment");
        };
        let chat_id = session.id;
        handoff_reply(
            &mut server,
            &mut codec,
            Some(start.request_id),
            &proof,
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot::default(),
                },
            },
        );
        for (offset, text, refusal) in [
            (0, "new", None),
            (3, "", Some(cache_read::ATTACHMENT_CHANGED)),
            (0, "new", None),
            (3, "", Some(cache_read::HIDDEN)),
            (0, "new", None),
            (3, "est", None),
        ] {
            let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ChatCommand {
                    chat_id,
                    command: Command::ReadTextCopy {
                        source: peer_source.clone(),
                        offset
                    },
                }
            );
            let message = if let Some(reason) = refusal {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::InvalidRequest,
                    reason,
                    false,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::ChatTextCopy {
                        chat_id,
                        page: TextCopyPage {
                            source: peer_source.clone(),
                            offset,
                            text: text.into(),
                            done: offset == 3,
                        },
                    },
                }
            };
            handoff_reply(
                &mut server,
                &mut codec,
                Some(request.request_id),
                &proof,
                message,
            );
        }
    });
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .unwrap();
    for _ in 0..2 {
        assert_eq!(
            client.copy_text(source.clone()).unwrap_err(),
            "Copy stopped when the chat view changed. Try copying again."
        );
        assert!(client.inner.text_copy_pending.lock().unwrap().is_empty());
        assert_eq!(client.inner.text_copies.load(Ordering::Acquire), 0);
    }
    assert_eq!(client.copy_text(source).unwrap(), "newest");
    peer.join().unwrap();
}

#[test]
fn text_copy_expired_deadline_does_not_wait_for_writer_or_send_a_frame() {
    let (stream, _server) = UnixStream::pair().unwrap();
    let wire = Mutex::new(Wire {
        stream,
        codec: FrameCodec::new(ipc::MAX_CLIENT_FRAME_BYTES),
        body_requested: Arc::new(AtomicBool::new(true)),
        announced: false,
        hidings: 0,
        waiting_finds: Vec::new(),
    });
    let _held = wire.lock().unwrap();
    let error = transmit_text_copy(
        &wire,
        &host_proof("expired-text-copy"),
        1,
        ClientRequest::ChatCommand {
            chat_id: TerminalId::new(),
            command: Command::ReadTextCopy {
                source: text_copy_source(1, 0),
                offset: 0,
            },
        },
        Instant::now(),
    )
    .unwrap_err();
    assert!(error.contains("timed out"));
}

/// The daemon would read the next frame as the rest of one cut short.
#[test]
fn a_request_cut_short_by_a_full_socket_ends_the_connection() {
    let (stream, mut server) = UnixStream::pair().unwrap();
    stream
        .set_write_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let wire = Mutex::new(Wire {
        stream,
        codec: FrameCodec::new(ipc::MAX_CLIENT_FRAME_BYTES),
        body_requested: Arc::new(AtomicBool::new(true)),
        announced: false,
        hidings: 0,
        waiting_finds: Vec::new(),
    });
    let text = "x".repeat(ipc::MAX_CLIENT_FRAME_BYTES / 2);
    let length = text.len();
    transmit(
        &wire,
        &host_proof("cut-short"),
        1,
        ClientRequest::ChatCommand {
            chat_id: TerminalId::new(),
            command: Command::Prompt {
                text,
                attachments: vec![],
                mode: super::super::PromptMode::Send,
            },
        },
    )
    .unwrap_err();
    let mut sent = Vec::new();
    io::Read::read_to_end(&mut server, &mut sent).expect("the connection ends");
    assert!(!sent.is_empty() && sent.len() < length);
}

#[test]
fn text_copy_wire_is_request_specific_bounded_and_pages_exact_raw_utf8() {
    let mut clients = Vec::new();
    let mut servers = Vec::new();
    let mut ready = Vec::new();
    let mut release = Vec::new();
    let mut finish = Vec::new();
    for client_index in 0..2_u64 {
        let (client, mut server) = UnixStream::pair().unwrap();
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let (finish_tx, finish_rx) = crossbeam_channel::bounded(1);
        ready.push(ready_rx);
        release.push(release_tx);
        finish.push(finish_tx);
        servers.push(thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = host_proof("text-copy-host");
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let respond =
                |codec: &mut FrameCodec, server: &mut UnixStream, request_id, response| {
                    codec
                        .write(
                            server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id,
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap();
                };
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                Some(connect.request_id),
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            );
            let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let ClientRequest::ChatStart { session, .. } = start.request else {
                panic!("start expected")
            };
            let chat_id = session.id;
            respond(
                &mut codec,
                &mut server,
                Some(start.request_id),
                ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        ..Default::default()
                    },
                },
            );
            for round in 0..2 {
                let first: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
                let second: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
                if round == 0 {
                    ready_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                // Coalesced view updates cannot consume requester-specific pages.
                respond(
                    &mut codec,
                    &mut server,
                    None,
                    ServerResponse::ChatSnapshot {
                        chat_id,
                        snapshot: Some(Snapshot {
                            generation: round + 2,
                            ..Default::default()
                        }),
                    },
                );
                for request in [second, first] {
                    let ClientRequest::ChatCommand {
                        chat_id: requested_chat,
                        command: Command::ReadTextCopy { source, offset },
                    } = request.request
                    else {
                        panic!("copy page expected")
                    };
                    assert_eq!(requested_chat, chat_id);
                    assert_eq!(source.token / 10, client_index);
                    let text = if round == 0 {
                        assert_eq!(offset, 0);
                        if source.token % 10 == 1 { "a" } else { "b" }
                            .repeat(super::super::TEXT_COPY_PAGE_BYTES)
                    } else {
                        assert_eq!(offset, super::super::TEXT_COPY_PAGE_BYTES as u64);
                        if source.token % 10 == 1 { "一" } else { "二" }.into()
                    };
                    respond(
                        &mut codec,
                        &mut server,
                        Some(request.request_id),
                        ServerResponse::ChatTextCopy {
                            chat_id,
                            page: super::super::TextCopyPage {
                                source,
                                offset,
                                text,
                                done: round == 1,
                            },
                        },
                    );
                }
            }
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        clients.push(
            ClientHandle::connect_on(
                crate::device::registry().primary(),
                client,
                omp_card(None, None),
                Intent::Start,
                None,
                false,
                None,
                None,
                |_| {},
            )
            .unwrap(),
        );
    }
    let mut requests = Vec::new();
    for (index, client) in clients.iter().enumerate() {
        for token in [1, 2] {
            let client = client.clone();
            requests.push((
                token,
                thread::spawn(move || {
                    client.copy_text(text_copy_source(
                        index as u64 * 10 + token,
                        super::super::TEXT_COPY_PAGE_BYTES as u64 + 3,
                    ))
                }),
            ));
        }
    }
    for event in ready {
        event.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    for client in &clients {
        assert!(
            client
                .copy_text(text_copy_source(99, 0))
                .unwrap_err()
                .contains("capacity")
        );
        assert_eq!(client.inner.text_copy_pending.lock().unwrap().len(), 2);
    }
    for event in release {
        event.send(()).unwrap();
    }
    for (token, request) in requests {
        let expected = format!(
            "{}{}",
            if token == 1 { "a" } else { "b" }.repeat(super::super::TEXT_COPY_PAGE_BYTES),
            if token == 1 { "一" } else { "二" }
        );
        assert_eq!(request.join().unwrap().unwrap(), expected);
    }
    for client in &clients {
        assert!(client.inner.text_copy_pending.lock().unwrap().is_empty());
        assert_eq!(client.inner.text_copies.load(Ordering::Acquire), 0);
    }
    for event in finish {
        event.send(()).unwrap();
    }
    for server in servers {
        server.join().unwrap();
    }
}

#[test]
fn file_changes_replies_are_request_specific_across_clients_and_coalesced_updates() {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let mut releases = Vec::new();
    let mut handles = Vec::new();
    let mut servers = Vec::new();
    let mut finish = Vec::new();
    for client_index in 0..2_u64 {
        let (client, mut server) = UnixStream::pair().unwrap();
        let ready_tx = ready_tx.clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        releases.push(release_tx);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        finish.push(done_tx);
        servers.push(thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            server
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let proof = host_proof("file-query-host");
            let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
            let respond =
                |codec: &mut FrameCodec, server: &mut UnixStream, request_id, response| {
                    codec
                        .write(
                            server,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id,
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap()
                };
            let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            respond(
                &mut codec,
                &mut server,
                Some(connect.request_id),
                ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            );
            let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let ClientRequest::ChatStart { session, .. } = start.request else {
                panic!("start expected")
            };
            let chat_id = session.id;
            respond(
                &mut codec,
                &mut server,
                Some(start.request_id),
                ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 1,
                        busy: true,
                        read_only_reason: Some("cached fixture".into()),
                        ..Default::default()
                    },
                },
            );
            let first: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            let second: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Watch publications intentionally coalesce before either query
            // reply; immutable results still return through their request IDs.
            for generation in [2, 3] {
                respond(
                    &mut codec,
                    &mut server,
                    None,
                    ServerResponse::ChatSnapshot {
                        chat_id,
                        snapshot: Some(Snapshot {
                            generation,
                            ..Default::default()
                        }),
                    },
                );
            }
            for request in [second, first] {
                let ClientRequest::ChatCommand { command, .. } = request.request else {
                    panic!("cache query expected")
                };
                let response = match command {
                    Command::LoadFileChanges { request_id, .. } => {
                        ServerResponse::ChatFileChanges {
                            chat_id,
                            summary: super::super::FileChangesSummary {
                                request_id,
                                total_files: client_index as usize + 1,
                                ..Default::default()
                            },
                        }
                    }
                    Command::LoadFileChangePatches {
                        request_id,
                        key,
                        cursor,
                        ..
                    } => ServerResponse::ChatFileChangePatches {
                        chat_id,
                        page: super::super::FileChangePage {
                            request_id,
                            key,
                            revision: 4,
                            patches: vec![],
                            next: cursor,
                            error: None,
                        },
                    },
                    _ => panic!("unexpected provider command"),
                };
                respond(&mut codec, &mut server, Some(request.request_id), response);
            }
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        handles.push(
            ClientHandle::connect_on(
                crate::device::registry().primary(),
                client,
                omp_card(None, None),
                Intent::Start,
                None,
                false,
                None,
                None,
                |_| {},
            )
            .unwrap(),
        );
    }
    for handle in &handles {
        assert!(
            handle
                .file_changes(Command::Interrupt)
                .unwrap_err()
                .contains("Expected a file changes cache query")
        );
    }
    let mut queries = Vec::new();
    for (client_index, handle) in handles.iter().enumerate() {
        let a = handle.clone();
        queries.push(thread::spawn(move || {
            match a
                .file_changes(Command::LoadFileChanges {
                    request_id: 100 + client_index as u64,
                    after: None,
                })
                .unwrap()
            {
                super::super::FileChangeReply::Files(summary) => {
                    assert_eq!(summary.request_id, 100 + client_index as u64);
                    assert_eq!(summary.total_files, client_index + 1);
                }
                _ => panic!("wrong query reply"),
            }
        }));
        let b = handle.clone();
        queries.push(thread::spawn(move || {
            let key = super::super::FileChangeKey {
                source: super::super::FileChangeSource::Conversation,
                path: format!("file{client_index}.rs"),
            };
            let cursor = super::super::FilePatchCursor {
                ordinal: 9,
                file_index: 0,
                offset: client_index + 1,
            };
            match b
                .file_changes(Command::LoadFileChangePatches {
                    request_id: 200 + client_index as u64,
                    key: key.clone(),
                    cursor: Some(cursor.clone()),
                    revision: 4,
                })
                .unwrap()
            {
                super::super::FileChangeReply::Patches(page) => {
                    assert_eq!(page.request_id, 200 + client_index as u64);
                    assert_eq!(page.key, key);
                    assert_eq!(page.next, Some(cursor));
                }
                _ => panic!("wrong query reply"),
            }
        }));
    }
    for _ in 0..2 {
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    for release in releases {
        release.send(()).unwrap();
    }
    for query in queries {
        query.join().unwrap();
    }
    for done in finish {
        done.send(()).unwrap();
    }
    for server in servers {
        server.join().unwrap();
    }
}
#[test]
fn retained_claude_pre_id_restore_records_authenticated_writer_lineage() {
    for learned in [false, true] {
        let mut source = omp_card(None, Some(host_proof("prior")));
        source.launch.provider = crate::agent::Provider::Claude;
        source.launch.recipe.program = "claude".into();
        source.native_continuity =
            super::super::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        let mut resolved = source.clone();
        resolved.proof = Some(host_proof("live"));
        resolved.launch.session_id = learned.then(|| CONVERSATION.into());
        let handle = restore_with_lineage(source.clone(), Some(resolved.clone()), |request| {
            let ClientRequest::ChatAttach { session } = request else {
                panic!("retained recovery must attach without starting");
            };
            let snapshot = Snapshot {
                session_id: session.launch.session_id.clone(),
                ..Default::default()
            };
            ServerMessage::Response {
                response: ServerResponse::ChatAttached { session, snapshot },
            }
        })
        .unwrap();
        assert_eq!(handle.upgrade_recovery(), Some(&(source, resolved)));
    }
}
#[test]
fn unavailable_presentation_disables_readiness_but_preserves_body_and_copy_authority() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (released, release) = std::sync::mpsc::channel();
    let (changed, changes) = std::sync::mpsc::channel();
    let session = omp_card(Some(CONVERSATION), Some(host_proof("presentation")));
    let source = session.clone();
    let body = Arc::new(super::super::Item {
        id: "retained-body".into(),
        role: super::super::Role::Assistant,
        content: super::super::ItemContent::Text {
            text: "Preserved private answer λ".into(),
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    });
    let initial = Snapshot {
        generation: 7,
        ready: true,
        session_id: source.launch.session_id.clone(),
        items: vec![body.clone()],
        text_copy_sources: super::super::TextCopySources {
            conversation_revision: 3,
            conversation: vec![Some(text_copy_source(11, 28))],
            ..Default::default()
        },
        ..Default::default()
    };
    let before = initial.clone();
    let ended = source.clone();
    let worker = thread::spawn(move || {
        server
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        server
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let proof = host_proof("presentation");
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let respond = |codec: &mut FrameCodec, server: &mut UnixStream, request_id, message| {
            codec
                .write(
                    server,
                    &ServerEnvelope {
                        version: PROTOCOL_VERSION,
                        request_id,
                        proof: proof.clone(),
                        message,
                    },
                )
                .unwrap();
        };
        let connect: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        respond(
            &mut codec,
            &mut server,
            Some(connect.request_id),
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        // A direct restart first reads any input the ended actor still held.
        let queue: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert_eq!(
            queue.request,
            ClientRequest::ChatReadExitedQueue {
                source: ended,
                execution: None,
            }
        );
        respond(
            &mut codec,
            &mut server,
            Some(queue.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatExitedQueue {
                    source: source.id,
                    queued: None,
                },
            },
        );
        let start: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(start.request, ClientRequest::ChatStart { .. }));
        respond(
            &mut codec,
            &mut server,
            Some(start.request_id),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: initial,
                },
            },
        );
        let command: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(command.request, ClientRequest::ChatCommand { .. }));
        respond(
            &mut codec,
            &mut server,
            Some(command.request_id),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                "one command was refused",
                true,
            )),
        );
        let visible: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            visible.request,
            ClientRequest::ChatVisibility { visible: true, .. }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(visible.request_id),
            ServerMessage::Response {
                response: ServerResponse::Accepted,
            },
        );
        respond(
            &mut codec,
            &mut server,
            None,
            ServerMessage::ChatChanged { chat_id: source.id },
        );
        let read: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ChatRead {
                after_generation: Some(7),
                ..
            }
        ));
        respond(
            &mut codec,
            &mut server,
            Some(read.request_id),
            ServerMessage::Error(ipc::ProtocolError::new(
                ipc::ProtocolErrorCode::TerminalUnavailable,
                "retained presentation is unavailable",
                true,
            )),
        );
        release.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        source.clone(),
        Intent::Start,
        None,
        false,
        None,
        None,
        move |wake| {
            if matches!(wake, Wake::Changed) {
                let _ = changed.send(());
            }
        },
    )
    .unwrap();
    let decoded_body = handle.snapshot().items[0].clone();
    assert_eq!(
        handle.send(Command::Refresh).unwrap_err(),
        "one command was refused"
    );
    assert!(
        handle.snapshot().ready,
        "request-specific refusal must not disable presentation"
    );
    assert_eq!(handle.snapshot().error, None);
    handle.set_visible(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let after = loop {
        let snapshot = handle.snapshot();
        if !snapshot.ready
            && snapshot.error.as_deref() == Some("retained presentation is unavailable")
        {
            break snapshot;
        }
        changes
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
    };
    assert!(!after.ready);
    assert_eq!(
        after.error.as_deref(),
        Some("retained presentation is unavailable")
    );
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.items, before.items);
    assert!(Arc::ptr_eq(&after.items[0], &decoded_body));
    assert_eq!(after.text_copy_sources, before.text_copy_sources);
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.exited, before.exited);
    assert_eq!(handle.session(), source);
    assert!(handle.inner.alive.load(Ordering::Acquire));
    released.send(()).unwrap();
    worker.join().unwrap();
}

// Test-only injected thread-factory failure, scoped to an exact fresh client.
// It exercises the real fallible empty-owner startup path before handshake.
static FAIL_RETIREMENT_START: Mutex<std::collections::BTreeSet<TerminalId>> =
    Mutex::new(std::collections::BTreeSet::new());

pub(super) fn fail_retirement_start(id: TerminalId) -> bool {
    FAIL_RETIREMENT_START
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id)
}

fn retirement_text(body: String) -> Arc<super::super::Item> {
    Arc::new(super::super::Item {
        id: "retirement-source".into(),
        role: super::super::Role::Assistant,
        started_at: None,
        at: None,
        content: super::super::ItemContent::Text {
            text: body,
            thinking: false,
            phase: Default::default(),
        },
    })
}

/// An actual existing FrameCodec/UnixStream connection; no provider fixture,
/// substitute JoinHandle, fabricated lifecycle or synthetic body ownership.
fn retirement_wire(
    session: Session,
    initial: Snapshot,
    update: Option<super::super::presentation::Presentation>,
    wake: impl Fn(Wake) + Send + Sync + 'static,
) -> (ClientHandle, JoinHandle<()>, std::sync::mpsc::Receiver<()>) {
    let (client, mut server) = UnixStream::pair().unwrap();
    let (eof, observed_eof) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = request.request else {
            panic!("expected actual ChatStart handshake")
        };
        let chat_id = session.id;
        handoff_reply(
            &mut server,
            &mut codec,
            Some(request.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: initial,
                },
            },
        );
        if let Some(update) = update {
            let visible: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
            assert!(matches!(
                visible.request,
                ClientRequest::ChatVisibility { visible: true, .. }
            ));
            handoff_reply(
                &mut server,
                &mut codec,
                None,
                &handoff_proof(),
                ServerMessage::Response {
                    response: ServerResponse::ChatUpdate { chat_id, update },
                },
            );
            let end: Option<ClientEnvelope> = codec.read(&mut server).unwrap();
            assert!(
                end.is_none(),
                "Drop shutdown must close the real connection while its reader is paused"
            );
            eof.send(()).unwrap();
        }
    });
    let client = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::Start,
        None,
        false,
        None,
        None,
        wake,
    )
    .unwrap();
    (client, worker, observed_eof)
}

#[test]
fn dropping_a_paused_client_hands_off_both_joins_without_blocking_other_retirements() {
    use super::super::presentation::{ItemChange, Presentation};
    let session = omp_card(None, None);
    let (paused, observed_pause) = std::sync::mpsc::channel();
    let (resume, released) = std::sync::mpsc::channel();
    PUBLICATION_GATES
        .lock()
        .unwrap()
        .insert(session.id, (paused, released));
    let before = retirement_text("before".into());
    let after = retirement_text("before tail".into());
    let update = Presentation {
        base_generation: 1,
        metadata: Snapshot {
            generation: 2,
            ..Default::default()
        },
        order: vec![after.id.clone()],
        changes: vec![ItemChange::between(Some(&before), &after)],
        children: vec![],
        file_changes_unchanged: false,
    };
    let (callback, callbacks) = std::sync::mpsc::channel();
    let (mut client, server, eof) = retirement_wire(
        session,
        Snapshot {
            generation: 1,
            items: vec![before],
            ..Default::default()
        },
        Some(update),
        move |wake| {
            let _ = callback.send(wake);
        },
    );
    let (finished, observed_finish) = std::sync::mpsc::channel();
    Arc::get_mut(&mut client.inner).unwrap().retirement_complete = Some(finished);
    let alive = client.inner.alive.clone();
    client.set_visible(true).unwrap();
    observed_pause.recv_timeout(Duration::from_secs(5)).unwrap();
    while callbacks.try_recv().is_ok() {}
    let (dropped, observed_drop) = std::sync::mpsc::channel();
    let dropping = thread::spawn(move || {
        drop(client);
        dropped.send(thread::current().id()).unwrap();
    });
    let returned_while_paused = observed_drop.recv_timeout(Duration::from_secs(1));
    let cancelled_while_paused = eof.recv_timeout(Duration::from_secs(1));
    let unfinished_was_retained = observed_finish.try_recv().is_err();
    let cancelled_before_resume = !alive.load(Ordering::Acquire);
    let no_callback_before_resume = callbacks.try_recv().is_err();
    // A second real owned payload has no connection threads to wait on.
    // It must retire while the first real connection remains gated.
    let mut independent = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    let (other_finished, other_observed) = std::sync::mpsc::channel();
    Arc::get_mut(&mut independent.inner)
        .unwrap()
        .retirement_complete = Some(other_finished);
    drop(independent);
    let other_retired_while_paused = other_observed.recv_timeout(Duration::from_secs(1));
    // Always release/retire the real held reader before judging results.
    resume.send(()).unwrap();
    dropping.join().unwrap();
    server.join().unwrap();
    let released_on = observed_finish
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let late: Vec<_> = callbacks.try_iter().collect();
    assert!(
        cancelled_before_resume,
        "alive must be fenced inline before the held reader resumes"
    );
    assert!(no_callback_before_resume);
    assert!(late.iter().any(|wake| matches!(wake, Wake::Changed)));
    assert!(
        late.iter()
            .any(|wake| matches!(wake, Wake::Disconnected(_))),
        "real queued callbacks may arrive after Drop returns; their UI Target must remain fenced"
    );
    let dropped_on =
        returned_while_paused.expect("dropping the last UI owner must not join its gated reader");
    assert!(
        cancelled_while_paused.is_ok(),
        "actual socket shutdown must remain inline"
    );
    assert!(
        unfinished_was_retained,
        "never claim destruction/join completion while the reader is gated"
    );
    assert_ne!(released_on, dropped_on);
    assert_eq!(
        other_retired_while_paused.unwrap(),
        released_on,
        "one unfinished reader must not head-of-line block another ready payload"
    );
}

#[test]
fn settled_reader_and_failed_join_release_the_actual_large_publication_off_the_dropping_thread() {
    let body = "large retained client body\n".repeat(200_000);
    let bytes = body.len();
    let (mut client, server, _) = retirement_wire(
        omp_card(None, None),
        Snapshot {
            generation: 1,
            items: vec![retirement_text(body)],
            ..Default::default()
        },
        None,
        |wake| {
            if matches!(wake, Wake::Disconnected(_)) {
                panic!("fixture settled reader failure");
            }
        },
    );
    server.join().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let reader_done = client
            .inner
            .reader
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_finished();
        let visibility_done = client
            .inner
            .visibility_worker
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_finished();
        if reader_done && visibility_done {
            break;
        }
        assert!(
            Instant::now() < until,
            "actual connection threads must settle before the final-owner test"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let publication = Arc::downgrade(&client.inner.publication);
    let state = client.inner.publication.current.load_full();
    assert_eq!(state.snapshot.transcript_bytes(), bytes);
    let snapshot = Arc::downgrade(&state.snapshot);
    let (body_released, body_completion) = std::sync::mpsc::channel();
    *state.retirement_complete.lock().unwrap() = Some(body_released);
    drop(state);
    let (finished, observed_finish) = std::sync::mpsc::channel();
    Arc::get_mut(&mut client.inner).unwrap().retirement_complete = Some(finished);
    let dropping_thread = thread::current().id();
    drop(client);
    let released_on = observed_finish
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert_ne!(
        released_on, dropping_thread,
        "even a settled connection's large last publication belongs off UI"
    );
    assert!(
        publication.upgrade().is_none(),
        "retirement must release the actual publication owner"
    );
    assert_eq!(
        body_completion
            .recv_timeout(Duration::from_secs(5))
            .unwrap(),
        released_on
    );
    assert!(
        snapshot.upgrade().is_none(),
        "retirement must destroy the final actual snapshot body, not only its handles"
    );
}

#[test]
fn a_panicking_payload_does_not_strand_later_clients() {
    struct CallbackOwner(std::sync::mpsc::Sender<std::thread::ThreadId>);
    impl Drop for CallbackOwner {
        fn drop(&mut self) {
            let _ = self.0.send(thread::current().id());
            // A second panic while unwinding would abort the whole test binary.
            if !thread::panicking() {
                panic!("fixture callback owner destructor");
            }
        }
    }
    let (destroyed, destruction) = std::sync::mpsc::channel();
    let owned = CallbackOwner(destroyed);
    let mut first = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    Arc::get_mut(&mut first.inner).unwrap().wake = Arc::new(move |_| {
        let _ = &owned;
    });
    let dropping_thread = thread::current().id();
    drop(first);
    let failed_on = destruction.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut next = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    let (finished, completion) = std::sync::mpsc::channel();
    Arc::get_mut(&mut next.inner).unwrap().retirement_complete = Some(finished);
    drop(next);
    assert_ne!(failed_on, dropping_thread);
    assert_eq!(
        completion.recv_timeout(Duration::from_secs(5)).unwrap(),
        failed_on,
        "the same process-owned worker must survive an ordinary payload destructor unwind"
    );
}

#[test]
fn retirement_worker_start_failure_refuses_before_handshake_or_payload_admission() {
    use std::io::Read;
    let session = omp_card(None, None);
    FAIL_RETIREMENT_START.lock().unwrap().insert(session.id);
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let result = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    );
    let Err(error) = result else {
        panic!("thread factory failure must refuse the client");
    };
    assert!(error.message.contains("retirement worker startup failed"));
    assert_eq!(
        server.read_to_end(&mut Vec::new()).unwrap(),
        0,
        "no Connect/ChatStart or body ownership may precede retirement admission"
    );
}

fn observed_large_publication() -> (
    Arc<Publication>,
    std::sync::Weak<Snapshot>,
    std::sync::mpsc::Receiver<std::thread::ThreadId>,
) {
    let body = "large publication last owner\n".repeat(400_000);
    let publication = Publication::initial(Snapshot {
        generation: 1,
        items: vec![retirement_text(body)],
        ..Default::default()
    });
    let snapshot = Arc::downgrade(&publication.snapshot);
    let (completed, completion) = std::sync::mpsc::channel();
    *publication.retirement_complete.lock().unwrap() = Some(completed);
    (publication, snapshot, completion)
}

#[test]
fn an_idle_hide_reports_the_installed_policy_without_another_source_frame() {
    use tracing::field::{Field, Visit};
    use tracing_subscriber::{Layer, layer::SubscriberExt};

    #[derive(Default)]
    struct Fields(BTreeMap<String, serde_json::Value>);
    impl Visit for Fields {
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().into(), value.into());
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.insert(field.name().into(), value.into());
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().into(), value.into());
        }
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0
                .insert(field.name().into(), format!("{value:?}").into());
        }
    }
    struct Observe {
        client: std::sync::Weak<Inner>,
        rows: Arc<Mutex<Vec<BTreeMap<String, serde_json::Value>>>>,
    }
    impl<S: tracing::Subscriber> Layer<S> for Observe {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            if fields.0.get("owner") != Some(&serde_json::json!("chat_client_policy")) {
                return;
            }
            let client = self.client.upgrade().expect("caller still owns the client");
            let _gate =
                client.publication.commit.try_lock().expect(
                    "diagnostic subscriber must run after the publication gate is unlocked",
                );
            self.rows.lock().unwrap().push(fields.0);
        }
    }

    let session = omp_card(None, None);
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let worker = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        handoff_handshake(&mut server, &mut codec);
        let request: ClientEnvelope = codec.read(&mut server).unwrap().unwrap();
        let ClientRequest::ChatStart { session, .. } = request.request else {
            panic!("expected real client attachment")
        };
        handoff_reply(
            &mut server,
            &mut codec,
            Some(request.request_id),
            &handoff_proof(),
            ServerMessage::Response {
                response: ServerResponse::ChatAttached {
                    session,
                    snapshot: Snapshot {
                        generation: 41,
                        items: vec![retirement_text("idle body".repeat(128 * 1024))],
                        ..Default::default()
                    },
                },
            },
        );
        // Keep the real reader idle: never send an ACK, snapshot, update or
        // other frame after attachment. Drain visibility only until Drop.
        while codec.read::<ClientEnvelope>(&mut server).unwrap().is_some() {}
    });
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .unwrap();
    let body = Arc::downgrade(&handle.snapshot().items[0]);
    let installed = handle.inner.publication.current.load_full();
    let (released, completion) = std::sync::mpsc::channel();
    *installed.retirement_complete.lock().unwrap() = Some(released);
    drop(installed);
    let rows = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(Observe {
        client: Arc::downgrade(&handle.inner),
        rows: rows.clone(),
    });
    crate::test_tracing::with_thread_subscriber(subscriber, || {
        handle.set_visible(false).unwrap();
        handle.set_visible(false).unwrap();
        assert!(handle.resident_snapshot_with_clock().is_none());
        assert_eq!(handle.snapshot().generation, 41);
        handle.set_visible(true).unwrap();
        // A show requests hydration; it must not claim the old body became
        // resident merely because interest changed while the source is idle.
        assert!(handle.resident_snapshot_with_clock().is_none());
        handle.set_visible(true).unwrap();
    });
    completion.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(body.upgrade().is_none());
    let observed = rows.lock().unwrap();
    assert_eq!(
        observed.len(),
        2,
        "unchanged calls must not spam policy events"
    );
    for (row, revision, requested, swapped) in [
        (&observed[0], 1, false, true),
        (&observed[1], 2, true, false),
    ] {
        assert_eq!(row["policy_revision"], revision);
        assert_eq!(row["published_generation"], 41);
        assert_eq!(row["published_resident"], false);
        assert_eq!(row["metadata_installed"], swapped);
        assert_eq!(row["requested_interested"], requested);
        assert_eq!(row["requested_retain_body"], requested);
        assert!(!row.contains_key("resident_bytes"));
        assert!(!row.contains_key("released"));
    }
    drop(observed);
    drop(handle);
    worker.join().unwrap();
}

#[test]
fn hiding_retires_the_actual_last_publication_body_off_the_caller() {
    let client = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    let (publication, body, completion) = observed_large_publication();
    let identity = Arc::downgrade(&publication);
    drop(client.inner.publication.current.swap(publication));
    let caller = thread::current().id();
    client.set_interest(false, false).unwrap();
    assert!(!client.inner.publication.current.load().resident);
    let destroyed_on = completion.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_ne!(destroyed_on, caller);
    assert!(identity.upgrade().is_none());
    assert!(
        body.upgrade().is_none(),
        "the actual large Snapshot must be released, not only a spare wrapper"
    );
}

#[test]
fn a_final_arc_swap_reader_guard_retires_its_body_off_the_reader() {
    let client = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    let (publication, body, completion) = observed_large_publication();
    drop(client.inner.publication.current.swap(publication));
    let guard = client.inner.publication.current.load();
    let original = Arc::as_ptr(&guard);
    let publications = client.inner.publication.clone();
    let writer = thread::spawn(move || {
        assert_eq!(
            publications.replace(
                Snapshot {
                    generation: 2,
                    ..Default::default()
                },
                &AtomicBool::new(true),
                false,
                false
            ),
            Some(true)
        );
    });
    writer.join().unwrap();
    assert_ne!(
        Arc::as_ptr(&client.inner.publication.current.load()),
        original
    );
    assert_eq!(
        guard.snapshot.generation, 1,
        "the real ArcSwap guard still owns the superseded publication"
    );
    assert!(body.upgrade().is_some());
    assert!(completion.try_recv().is_err());
    let reader = thread::current().id();
    drop(guard);
    assert_ne!(
        completion.recv_timeout(Duration::from_secs(5)).unwrap(),
        reader
    );
    assert!(body.upgrade().is_none());
}

#[test]
fn ordinary_reader_replacement_disposes_its_previous_body_on_that_reader() {
    use super::super::presentation::{ItemChange, Presentation};
    let body = "source reader disposal\n".repeat(200_000);
    let before = retirement_text(body.clone());
    let after = retirement_text(body + "tail");
    let update = Presentation {
        base_generation: 1,
        metadata: Snapshot {
            generation: 2,
            ..Default::default()
        },
        order: vec![after.id.clone()],
        changes: vec![ItemChange::between(Some(&before), &after)],
        children: vec![],
        file_changes_unchanged: false,
    };
    let (client, server, eof) = retirement_wire(
        omp_card(None, None),
        Snapshot {
            generation: 1,
            items: vec![before],
            ..Default::default()
        },
        Some(update),
        |_| {},
    );
    let reader = client
        .inner
        .reader
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .thread()
        .id();
    let current = client.inner.publication.current.load_full();
    let previous_body = Arc::downgrade(&current.snapshot);
    let (completed, completion) = std::sync::mpsc::channel();
    *current.retirement_complete.lock().unwrap() = Some(completed);
    drop(current);
    client.set_visible(true).unwrap();
    let disposal = completion.recv_timeout(Duration::from_secs(5));
    // Release/finish the real wire before judging the thread oracle.
    drop(client);
    eof.recv_timeout(Duration::from_secs(5)).unwrap();
    server.join().unwrap();
    assert_eq!(
        disposal.unwrap(),
        reader,
        "ordinary source updates must keep actual prior-body disposal on their producer, preserving backpressure"
    );
    assert!(previous_body.upgrade().is_none());
}

#[test]
fn retirement_initialization_retries_after_a_thread_factory_error() {
    let initializer = ClientRetirementInitializer::new();
    let starts = AtomicUsize::new(0);
    let failure = initializer.get_or_start(|| {
        starts.fetch_add(1, Ordering::Relaxed);
        ClientRetirement::start_with(|_| Err(io::Error::from(io::ErrorKind::WouldBlock)))
    });
    assert!(failure.is_err());
    assert!(
        initializer.owner.get().is_none(),
        "failed startup must not poison later admission"
    );
    let owner = initializer
        .get_or_start(|| {
            starts.fetch_add(1, Ordering::Relaxed);
            ClientRetirement::start_with(|worker| {
                thread::Builder::new()
                    .name("chat-retire-initializer-fixture".into())
                    .spawn(worker)
            })
        })
        .unwrap();
    let same = initializer
        .get_or_start(|| panic!("a successful owner must be reused without another worker spawn"))
        .unwrap();
    assert!(Arc::ptr_eq(&owner, &same));
    assert_eq!(
        starts.load(Ordering::Relaxed),
        2,
        "one failed attempt and one actual successful worker"
    );
    let worker = owner.worker.lock().unwrap().as_ref().unwrap().thread().id();
    // Exercise real payload admission after successful retry, not merely a
    // stored flag. The isolated worker is process-owned, just like shared().
    let mut client = ClientHandle::fixture(omp_card(None, None), Snapshot::default());
    let inner = Arc::get_mut(&mut client.inner).unwrap();
    inner.retirement = owner;
    let (finished, completion) = std::sync::mpsc::channel();
    inner.retirement_complete = Some(finished);
    drop(client);
    assert_eq!(
        completion.recv_timeout(Duration::from_secs(5)).unwrap(),
        worker
    );
}

/// A fixture daemon end of one connection: answers each `Connect` as
/// `live`, refuses everything else with `refusal`, and returns, once the
/// chat closes the connection, how many `Connect`s it read and the other
/// requests in order.
fn count_handshakes(
    mut peer: UnixStream,
    live: HostSessionProof,
    refusal: &'static str,
) -> (usize, Vec<ClientRequest>) {
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut connects = 0;
    let mut requests = Vec::new();
    while let Some(envelope) = ipc::read_frame::<ClientEnvelope>(&mut peer).unwrap() {
        let message = match envelope.request {
            ClientRequest::Connect { .. } => {
                connects += 1;
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: live.clone(),
                        resumed: Vec::new(),
                    },
                }
            }
            request => {
                requests.push(request);
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::InvalidRequest,
                    refusal,
                    false,
                ))
            }
        };
        ipc::write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(envelope.request_id),
                proof: live.clone(),
                message,
            },
        )
        .unwrap();
    }
    (connects, requests)
}

/// A chat handed the connection that proved its daemon ready goes on over
/// it: its first request follows that handshake, with no second `Connect`
/// (#3155).
#[test]
fn a_chat_on_its_readiness_connection_handshakes_once() {
    const REFUSAL: &str = "fixture refuses the start";
    let (stream, peer) = UnixStream::pair().unwrap();
    let live = host_proof("current");
    let daemon = thread::spawn(move || count_handshakes(peer, live, REFUSAL));
    let ready = crate::control::ControlClient::from_stream(stream).unwrap();
    let failure = ClientHandle::connect_on(
        crate::device::registry().primary(),
        ready,
        omp_card(None, None),
        Intent::Start,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .err()
    .expect("the fixture refuses the start");
    assert_eq!(failure.message, REFUSAL);
    let (connects, requests) = daemon.join().unwrap();
    assert_eq!(connects, 1, "the chat handshook again: {requests:?}");
    assert_eq!(requests.len(), 1, "{requests:?}");
}

/// A proven connection to a daemon other than the one a chat must reach
/// fails as that daemon's own refusal of the chat's `Connect` would, and
/// asks it nothing.
#[test]
fn a_proven_connection_to_another_daemon_fails_as_its_refusal_would() {
    let expected = host_proof("source");
    let live = host_proof("current");
    // The daemon's refusal of a `Connect` naming another incarnation.
    let (bare, mut peer) = UnixStream::pair().unwrap();
    let refused = live.clone();
    let daemon = thread::spawn(move || {
        let hello: ClientEnvelope = ipc::read_frame(&mut peer).unwrap().unwrap();
        let ClientRequest::Connect { expected_host, .. } = hello.request else {
            panic!("expected the chat's handshake");
        };
        ipc::write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: refused.clone(),
                message: ServerMessage::Error(
                    ipc::validate_proof(expected_host.as_ref(), &refused).unwrap_err(),
                ),
            },
        )
        .unwrap();
    });
    let start = |stream: ChatStream| {
        ClientHandle::connect_on(
            crate::device::registry().primary(),
            stream,
            omp_card(None, None),
            Intent::Start,
            Some(expected.clone()),
            false,
            None,
            None,
            |_| {},
        )
        .err()
        .expect("another daemon refuses the chat")
    };
    let refusal = start(ChatStream::Bare(bare));
    daemon.join().unwrap();

    let (stream, peer) = UnixStream::pair().unwrap();
    let daemon = thread::spawn(move || count_handshakes(peer, live, "asked after the refusal"));
    let ready = crate::control::ControlClient::from_stream(stream).unwrap();
    assert_eq!(start(ready.into()), refusal);
    let (connects, requests) = daemon.join().unwrap();
    assert_eq!(connects, 1);
    assert!(requests.is_empty(), "{requests:?}");
}

/// Starting a chat makes one connection to the daemon, the one whose
/// handshake proved it ready, rather than a readiness check and then a
/// connection of its own (#3155).
#[test]
fn starting_a_chat_connects_to_the_daemon_once() {
    const CHILD: &str = "CAGENTS_TEST_CHAT_START_CONNECTS_ONCE";
    const REFUSAL: &str = "fixture refuses the start";
    if std::env::var_os(CHILD).is_some() {
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&paths.directory)
            .unwrap();
        let listener = crate::descriptor::bind(&paths.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let returned = Arc::new(AtomicBool::new(false));
        let chat_returned = returned.clone();
        let daemon = thread::spawn(move || {
            // Every connection the chat made, read until it closed each.
            let mut connections: Vec<thread::JoinHandle<_>> = Vec::new();
            loop {
                match crate::descriptor::accept(&listener) {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let live = host_proof("current");
                        connections.push(thread::spawn(move || {
                            count_handshakes(stream, live, REFUSAL)
                        }));
                    }
                    // The chat has returned, so all its connections were
                    // made: none is still to come once the backlog is empty.
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && chat_returned.load(Ordering::Acquire) =>
                    {
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            }
            connections
                .into_iter()
                .map(|connection| connection.join().unwrap())
                .collect::<Vec<_>>()
        });
        let failure = ClientHandle::connect(
            crate::device::registry().primary(),
            omp_card(None, None),
            Intent::Start,
            None,
            false,
            |_| {},
        )
        .err()
        .expect("the fixture refuses the start");
        returned.store(true, Ordering::Release);
        assert_eq!(failure.message, REFUSAL);
        let handshakes = daemon.join().unwrap();
        assert_eq!(
            handshakes.len(),
            1,
            "a chat start connected more than once: {handshakes:?}"
        );
        assert_eq!(handshakes[0].0, 1, "{handshakes:?}");
        assert_eq!(handshakes[0].1.len(), 1, "{handshakes:?}");
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for directory in ["home", "runtime", "config", "data", "cache"] {
        std::fs::create_dir(root.path().join(directory)).unwrap();
    }
    let name = std::thread::current().name().unwrap().to_owned();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--nocapture"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path().join("home"))
        .env("XDG_RUNTIME_DIR", root.path().join("runtime"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env(CHILD, "1");
    if let Some(authority) = std::env::var_os(crate::agent_execution::AUTHORITY_ENV) {
        command.env(crate::agent_execution::AUTHORITY_ENV, authority);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed; 0 failed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A local native chat handshake offers the identity only once the process
/// asks for this computer's ID, and keeps what the daemon reports. Before,
/// its hello is the one it has always written.
#[test]
fn a_local_chat_handshake_offers_the_identity_only_once_asked() {
    use crate::device::{DeviceEndpoint, DeviceId};
    use ipc::capabilities::{Capabilities, Capability, read_hello};
    use ipc::named::{ChatFind, ChatStop, ChatTaskStop, ResolveExistingChat};

    const CHILD: &str = "CAGENTS_TEST_LOCAL_CHAT_IDENTITY";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let name = std::thread::current().name().unwrap().to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env("XDG_RUNTIME_DIR", root.path())
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let socket = crate::terminal::ipc::local_daemon_socket_path().unwrap();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let id: DeviceId = "6f1d2c64-0f5c-4c5e-9d0a-7f3f6c1c2b11".parse().unwrap();
    // One handshake with a daemon at `path` that reports `id` when asked.
    // Returns what the daemon heard.
    let handshake = |path: &std::path::Path| {
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        let daemon = thread::spawn(move || {
            let (mut server, _) = listener.accept().unwrap();
            let hello = read_hello::<ClientEnvelope>(&mut server, ipc::MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
            let offer = hello.capabilities.unwrap().unwrap();
            let proof = host_proof("local");
            let reply = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.envelope.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            };
            let answer = Capabilities::supported().intersect(offer);
            let reported = answer.contains(Capability::DeviceIdentity).then_some(id);
            ipc::write_frame(&mut server, &answer.with_device_id(reply, reported)).unwrap();
            (offer, hello.device_id)
        });
        let mut stream = UnixStream::connect(path).unwrap();
        connect_handshake(
            &mut stream,
            &mut FrameCodec::new(ipc::MAX_FRAME_BYTES),
            None,
            CHAT_ATTACH_TIMEOUT,
        )
        .unwrap_or_else(|_| panic!("the local chat handshake completes"));
        std::fs::remove_file(path).unwrap();
        daemon.join().unwrap()
    };
    let today = Capabilities::only(ResolveExistingChat::CAPABILITY)
        .with(ChatFind::CAPABILITY)
        .with(ChatStop::CAPABILITY)
        .with(ChatTaskStop::CAPABILITY)
        .with(Capability::ChatClaudeSettings)
        .with(Capability::ChatResumesAfterStop)
        .with(Capability::DaemonLeaving)
        .with(Capability::ChatBranchBefore)
        .with(Capability::ChatAttachLean)
        .with(Capability::ChatReadLean);

    assert_eq!(handshake(&socket), (today, None));
    assert_eq!(DeviceEndpoint::LOCAL.device_id(), None);

    crate::device::offer_local_identity();
    // Another daemon's socket is not this computer's daemon.
    let elsewhere = tempfile::tempdir().unwrap();
    assert_eq!(
        handshake(&elsewhere.path().join("daemon.sock")),
        (today, None)
    );
    assert_eq!(DeviceEndpoint::LOCAL.device_id(), None);

    assert_eq!(
        handshake(&socket),
        (today.with(Capability::DeviceIdentity), None)
    );
    assert_eq!(DeviceEndpoint::LOCAL.device_id(), Some(id));
}

/// A window newer than the daemon greets it once more on the same connection,
/// in the daemon's protocol, and its codec keeps to that.
#[test]
fn a_chat_greets_an_older_daemon_again_in_its_own_protocol() {
    let next = PROTOCOL_VERSION + 1;
    let (mut stream, mut server) = UnixStream::pair().unwrap();
    let daemon = thread::spawn(move || {
        for version in [next, PROTOCOL_VERSION] {
            let greeting: ClientEnvelope = ipc::read_frame(&mut server).unwrap().unwrap();
            assert_eq!(greeting.version, version);
            let proof = host_proof("older");
            let message = if version == next {
                ServerMessage::Error(ipc::ProtocolError::new(
                    ipc::ProtocolErrorCode::UnsupportedVersion,
                    "refused",
                    false,
                ))
            } else {
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                }
            };
            ipc::write_frame(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(greeting.request_id),
                    proof,
                    message,
                },
            )
            .unwrap();
        }
    });
    let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
    codec.speak(next);
    let (run, _) = connect_handshake(&mut stream, &mut codec, None, CHAT_ATTACH_TIMEOUT)
        .unwrap_or_else(|_| panic!("the older daemon takes the second greeting"));
    assert_eq!(run.proof, host_proof("older"));
    assert_eq!(codec.protocol(), PROTOCOL_VERSION);
    daemon.join().unwrap();
}

#[test]
fn attach_accepts_early_side_answer_before_attached_reply() {
    let proof = host_proof("live");
    let session = omp_card(Some(CONVERSATION), Some(proof.clone()));
    let chat_id = session.id;
    let expected = crate::chat::SideAnswer::answered("early-side-1", "arrived before attached");
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let server_proof = proof.clone();
    let server_answer = expected.clone();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let hello = codec.read::<ClientEnvelope>(&mut server).unwrap().unwrap();
        assert!(matches!(hello.request, ClientRequest::Connect { .. }));
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: server_proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: server_proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
        let attach = codec.read::<ClientEnvelope>(&mut server).unwrap().unwrap();
        let ClientRequest::ChatAttach { session } = attach.request else {
            panic!("expected ChatAttach, got {:?}", attach.request);
        };
        // Unsolicited SideAnswer arrives ahead of the correlated ChatAttached reply.
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: server_proof.clone(),
                    message: ServerMessage::ChatSideAnswer {
                        chat_id,
                        answer: server_answer,
                    },
                },
            )
            .unwrap();
        codec
            .write(
                &mut server,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(attach.request_id),
                    proof: server_proof,
                    message: ServerMessage::Response {
                        response: ServerResponse::ChatAttached {
                            session,
                            snapshot: Snapshot {
                                session_id: Some(CONVERSATION.into()),
                                ready: true,
                                ..Default::default()
                            },
                        },
                    },
                },
            )
            .unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });

    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::RestoreExisting,
        None,
        false,
        None,
        Some(AttachmentTarget::Exact),
        move |wake| {
            if let Wake::SideAnswer(answer) = wake {
                let _ = wake_tx.send(answer);
            }
        },
    )
    .expect("early ChatSideAnswer before ChatAttached must not abort attachment");
    assert_eq!(
        wake_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        expected
    );
    drop(handle);
    let _ = release_tx.send(());
    peer.join().unwrap();
}

#[test]
fn lean_attach_and_read_defer_subagents_and_fetch_on_focus() {
    use crate::agent::Provider;
    use crate::chat::{
        Item, ItemContent, Phase, Role, Skill, SlashCommand, Subagent, ToolStatus,
        lean::{self, LeanDelta, OrderDelta, ReadReply},
        presentation::ItemChange,
    };
    use ipc::capabilities::Capabilities;
    use ipc::named::{
        ChatAttachLean, ChatAttachLeanReply, ChatReadLean, Frame, NamedEnvelope, Operation as _,
    };

    let proof = host_proof("lean");
    let mut session = omp_card(Some(CONVERSATION), Some(proof.clone()));
    session.launch.provider = Provider::Claude;
    let chat_id = session.id;
    let item = |id: &str, text: &str, at: u64| {
        Arc::new(Item {
            id: id.into(),
            role: Role::Assistant,
            started_at: Some(at),
            at: Some(at),
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
        })
    };
    let mut full = Snapshot {
        generation: 1,
        session_id: Some(CONVERSATION.into()),
        ready: true,
        busy: true,
        commands: (0..20)
            .map(|i| SlashCommand {
                name: format!("cmd-{i}"),
                description: "Repeated command description".into(),
            })
            .collect(),
        skills: (0..15)
            .map(|i| Skill {
                name: format!("skill-{i}"),
                description: "Repeated skill description".into(),
                invocation: format!("/skill-{i}"),
            })
            .collect(),
        items: vec![item("p-0", "hello", 1000)],
        subagents: (0..8)
            .map(|c| Subagent {
                id: format!("sub-{c}"),
                kind: "Explore".into(),
                description: format!("Task {c}"),
                status: if c == 7 {
                    ToolStatus::Running
                } else {
                    ToolStatus::Succeeded
                },
                model: None,
                waiting: false,
                detail: String::new(),
                background: false,
                items: vec![item(&format!("c-{c}-0"), &"z".repeat(4096), 2000 + c)],
            })
            .collect(),
        ..Default::default()
    };
    let mut full_gen2 = full.clone();
    full_gen2.generation = 2;
    full_gen2.items = vec![item("p-0", "hello world", 1005)];
    let expected_sub3_items = full_gen2.subagents[3].items.clone();

    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_proof = proof.clone();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let hello =
            ipc::capabilities::read_hello::<ClientEnvelope>(&mut server, ipc::MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
        let offered = hello.capabilities.unwrap().unwrap();
        assert!(offered.contains(ChatAttachLean::CAPABILITY));
        assert!(offered.contains(ChatReadLean::CAPABILITY));
        let answered =
            Capabilities::only(ChatAttachLean::CAPABILITY).with(ChatReadLean::CAPABILITY);
        codec
            .write(
                &mut server,
                &answered.with_frame(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.envelope.request_id),
                    proof: server_proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: server_proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                }),
            )
            .unwrap();
        // Expect ChatAttachLean instead of baseline ChatAttach.
        let Frame::Named(attach) = codec
            .read_decoding(&mut server, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap()
        else {
            panic!("expected Named ChatAttachLean");
        };
        assert_eq!(attach.capability(), Some(ChatAttachLean::CAPABILITY));
        let ChatAttachLean {
            session,
            open_history,
        } = attach.decode_payload().unwrap();
        assert!(!open_history);
        let (summaries, sections, _) =
            lean::strip_snapshot(session.launch.provider, &mut full, None);
        let attach_reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            attach.request_id,
            server_proof.clone(),
            ChatAttachLean::CAPABILITY,
            ChatAttachLeanReply {
                session,
                snapshot: full.clone(),
                subagents: summaries,
                sections,
            },
        )
        .unwrap();
        codec.write(&mut server, &attach_reply.wire()).unwrap();

        // Expect visibility=true, then send ChatChanged, then serve ChatReadLean delta.
        let mut served_delta = false;
        let mut served_subagent = false;
        loop {
            match codec.read_decoding(&mut server, Frame::<ClientEnvelope>::decode) {
                Ok(Some(Frame::Baseline(envelope))) => {
                    if let ClientRequest::ChatVisibility { visible: true, .. } = envelope.request {
                        codec
                            .write(
                                &mut server,
                                &ServerEnvelope {
                                    version: PROTOCOL_VERSION,
                                    request_id: Some(envelope.request_id),
                                    proof: server_proof.clone(),
                                    message: ServerMessage::Response {
                                        response: ServerResponse::Accepted,
                                    },
                                },
                            )
                            .unwrap();
                        codec
                            .write(
                                &mut server,
                                &ServerEnvelope {
                                    version: PROTOCOL_VERSION,
                                    request_id: None,
                                    proof: server_proof.clone(),
                                    message: ServerMessage::ChatChanged { chat_id },
                                },
                            )
                            .unwrap();
                    }
                }
                Ok(Some(Frame::Named(named)))
                    if named.capability() == Some(ChatReadLean::CAPABILITY) =>
                {
                    let ChatReadLean(ask) = named.decode_payload().unwrap();
                    let reply = if !served_delta {
                        served_delta = true;
                        assert_eq!(ask.after_generation, Some(1));
                        assert_eq!(ask.focused_subagent, None);
                        let change = ItemChange::between(
                            Some(full.items[0].as_ref()),
                            full_gen2.items[0].as_ref(),
                        );
                        let delta = LeanDelta::from_state(
                            Provider::Claude,
                            1,
                            &full_gen2,
                            &full.items,
                            vec![change],
                            &Default::default(),
                            &ask,
                        );
                        assert_eq!(delta.order, OrderDelta::Unchanged);
                        assert!(delta.commands.is_none());
                        assert!(delta.skills.is_none());
                        assert!(delta.focused_child.is_none());
                        ReadReply::Delta(Box::new(delta))
                    } else {
                        served_subagent = true;
                        assert_eq!(ask.focused_subagent.as_deref(), Some("sub-3"));
                        assert!(!ask.has_focused_items);
                        ReadReply::Subagent {
                            generation: 2,
                            id: "sub-3".into(),
                            items: full_gen2.subagents[3].items.clone(),
                        }
                    };
                    let envelope = NamedEnvelope::new(
                        PROTOCOL_VERSION,
                        named.request_id,
                        server_proof.clone(),
                        ChatReadLean::CAPABILITY,
                        reply,
                    )
                    .unwrap();
                    codec.write(&mut server, &envelope.wire()).unwrap();
                    if served_subagent {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    let (wake_tx, wake_rx) = std::sync::mpsc::channel();
    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::RestoreExisting,
        None,
        false,
        None,
        Some(AttachmentTarget::Exact),
        move |wake| {
            let _ = wake_tx.send(wake);
        },
    )
    .expect("lean attach succeeds");

    // Initial snapshot has deferred subagent transcripts + intact summaries.
    let initial = handle.snapshot();
    assert!(initial.subagents.iter().all(|a| a.items.is_empty()));
    assert!(initial.subagent_has_items(&initial.subagents[3]));
    assert_eq!(
        initial.subagent_started_at(&initial.subagents[3]),
        Some(2003)
    );
    assert_eq!(
        initial.subagent_running_activity(&initial.subagents[7]),
        "Responding"
    );

    // Show the chat -> receives LeanDelta for generation 2.
    handle.set_visible(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot().generation < 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for lean delta"
        );
        let _ = wake_rx.recv_timeout(Duration::from_millis(50));
    }
    let gen2 = handle.snapshot();
    assert_eq!(gen2.generation, 2);
    assert!(matches!(
        &gen2.items[0].content,
        ItemContent::Text { text, .. } if text == "hello world"
    ));
    assert!(gen2.subagents[3].items.is_empty());

    // Focus sub-3 -> fetches ONLY sub-3's transcript on demand.
    handle.focus_subagent(Some("sub-3".into())).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot().subagents[3].items.is_empty() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for focused subagent items"
        );
        let _ = wake_rx.recv_timeout(Duration::from_millis(50));
    }
    let loaded = handle.snapshot();
    assert_eq!(loaded.subagents[3].items, expected_sub3_items);
    // Other subagents remain unloaded.
    assert!(loaded.subagents[0].items.is_empty());

    drop(handle);
    peer.join().unwrap();
}

#[test]
fn lean_open_history_strips_subagents() {
    use crate::agent::Provider;
    use crate::chat::{Item, ItemContent, Phase, Role, Subagent, ToolStatus, lean};
    use ipc::capabilities::Capabilities;
    use ipc::named::{
        ChatAttachLean, ChatAttachLeanReply, ChatOpenHistory, ChatReadLean, Frame, NamedEnvelope,
        Operation as _,
    };

    let proof = host_proof("lean-history");
    let mut session = omp_card(Some(CONVERSATION), None);
    session.launch.provider = Provider::Claude;
    let item = |id: &str, text: &str, at: u64| {
        Arc::new(Item {
            id: id.into(),
            role: Role::Assistant,
            started_at: Some(at),
            at: Some(at),
            content: ItemContent::Text {
                text: text.into(),
                thinking: false,
                phase: Phase::Final,
            },
        })
    };
    let mut full = Snapshot {
        generation: 1,
        session_id: Some(CONVERSATION.into()),
        ready: true,
        items: vec![item("p-0", "saved answer", 1000)],
        subagents: vec![Subagent {
            id: "sub-0".into(),
            kind: "Explore".into(),
            description: "Saved subagent".into(),
            status: ToolStatus::Succeeded,
            model: None,
            waiting: false,
            detail: String::new(),
            background: false,
            items: vec![item("c-0", &"z".repeat(4096), 2000)],
        }],
        ..Default::default()
    };

    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    server
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server_proof = proof.clone();
    let peer = thread::spawn(move || {
        let mut codec = FrameCodec::new(ipc::MAX_FRAME_BYTES);
        let hello =
            ipc::capabilities::read_hello::<ClientEnvelope>(&mut server, ipc::MAX_FRAME_BYTES)
                .unwrap()
                .unwrap();
        let answered = Capabilities::only(ChatOpenHistory::CAPABILITY)
            .with(ChatAttachLean::CAPABILITY)
            .with(ChatReadLean::CAPABILITY);
        codec
            .write(
                &mut server,
                &answered.with_frame(ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.envelope.request_id),
                    proof: server_proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: server_proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                }),
            )
            .unwrap();
        let Frame::Named(attach) = codec
            .read_decoding(&mut server, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap()
        else {
            panic!("expected Named ChatAttachLean for Intent::OpenHistory");
        };
        assert_eq!(attach.capability(), Some(ChatAttachLean::CAPABILITY));
        let ChatAttachLean {
            mut session,
            open_history,
        } = attach.decode_payload().unwrap();
        assert!(open_history);
        session.proof = Some(server_proof.clone());
        let (summaries, sections, _) =
            lean::strip_snapshot(session.launch.provider, &mut full, None);
        let attach_reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            attach.request_id,
            server_proof,
            ChatAttachLean::CAPABILITY,
            ChatAttachLeanReply {
                session,
                snapshot: full,
                subagents: summaries,
                sections,
            },
        )
        .unwrap();
        codec.write(&mut server, &attach_reply.wire()).unwrap();
    });

    let handle = ClientHandle::connect_on(
        crate::device::registry().primary(),
        client,
        session,
        Intent::OpenHistory,
        None,
        false,
        None,
        None,
        |_| {},
    )
    .expect("lean open_history succeeds");

    let initial = handle.snapshot();
    assert_eq!(initial.items.len(), 1);
    assert!(initial.subagents[0].items.is_empty());
    assert!(initial.subagent_has_items(&initial.subagents[0]));
    assert_eq!(
        initial.subagent_started_at(&initial.subagents[0]),
        Some(2000)
    );

    drop(handle);
    peer.join().unwrap();
}
