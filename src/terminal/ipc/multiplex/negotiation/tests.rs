use std::{io::Write, net::Shutdown, sync::mpsc, thread, time::Duration};

use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::ipc::{PROTOCOL_VERSION, read_frame, write_frame},
};

const LEGACY: u16 = PROTOCOL_VERSION;
const OFFERED: u16 = LEGACY + 1;

fn host(incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("fixture"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}

fn response(version: u16, proof: &HostSessionProof, message: ServerMessage) -> ServerEnvelope {
    ServerEnvelope {
        version,
        proof: proof.clone(),
        request_id: Some(CONNECT_REQUEST_ID),
        message,
    }
}

fn connected(version: u16, proof: &HostSessionProof) -> ServerEnvelope {
    response(
        version,
        proof,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof.clone(),
                resumed: Vec::new(),
            },
        },
    )
}

fn refusal(version: u16, pin: &HostSessionProof, code: ProtocolErrorCode) -> ServerEnvelope {
    response(
        version,
        pin,
        ServerMessage::Error(ProtocolError::new(code, "fixture refusal", false)),
    )
}

fn pair() -> (UnixStream, UnixStream) {
    let (client, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    (client, peer)
}

fn request(peer: &mut UnixStream, offered: u16, pin: &HostSessionProof) {
    let sent: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(sent.version, offered);
    assert_eq!(sent.request_id, CONNECT_REQUEST_ID);
    assert_eq!(sent.proof, None);
    assert_eq!(
        sent.request,
        ClientRequest::Connect {
            expected_host: Some(pin.clone()),
            resume: Vec::new(),
        }
    );
}

fn original_budget() -> Instant {
    Instant::now() + Duration::from_secs(4)
}

#[test]
fn an_accepted_offer_hands_the_live_ordinary_socket_back() {
    let host = host("original");
    let (client, mut peer) = pair();
    write_frame(&mut peer, &connected(OFFERED, &host)).unwrap();
    let following = ServerEnvelope {
        version: OFFERED,
        request_id: Some(CONNECT_REQUEST_ID + 1),
        proof: host.clone(),
        message: ServerMessage::Response {
            response: ServerResponse::Accepted,
        },
    };
    write_frame(&mut peer, &following).unwrap();

    let mut initial_socket = Some(client);
    let mut selected = connect(OFFERED, LEGACY, &host, original_budget(), |_| {
        Ok(initial_socket.take().expect("exactly one dial"))
    })
    .unwrap();

    request(&mut peer, OFFERED, &host);
    assert_eq!(selected.protocol, OFFERED);
    assert_eq!(selected.proof, host);
    assert_eq!(selected.next_request_id, CONNECT_REQUEST_ID + 1);
    selected
        .stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        read_frame::<ServerEnvelope>(&mut selected.stream).unwrap(),
        Some(following)
    );
}

#[test]
fn a_correlated_legacy_refusal_dials_a_fresh_socket_for_the_same_host() {
    let host = host("original");
    let (candidate, mut candidate_peer) = pair();
    let (old, mut old_peer) = pair();
    write_frame(
        &mut candidate_peer,
        &refusal(LEGACY, &host, ProtocolErrorCode::UnsupportedVersion),
    )
    .unwrap();
    write_frame(&mut old_peer, &connected(LEGACY, &host)).unwrap();

    let budget = original_budget();
    let mut sockets = [candidate, old].into_iter();
    let mut attempts = 0;
    let selected = connect(OFFERED, LEGACY, &host, budget, |deadline| {
        assert_eq!(deadline, budget);
        attempts += 1;
        if attempts == 2 {
            request(&mut candidate_peer, OFFERED, &host);
            // The first socket is closed by the driver before it redials
            // even if the peer leaves its own write half open.
            assert!(
                read_frame::<ClientEnvelope>(&mut candidate_peer)
                    .unwrap()
                    .is_none()
            );
        }
        Ok(sockets.next().expect("at most two dials"))
    })
    .unwrap();
    request(&mut old_peer, LEGACY, &host);
    assert_eq!(attempts, 2);
    assert_eq!(selected.protocol, LEGACY);
    assert_eq!(selected.proof, host);
}

#[test]
fn a_different_daemon_cannot_complete_the_legacy_fallback() {
    let pinned = host("original");
    let replacement = host("replacement");
    let (candidate, mut candidate_peer) = pair();
    let (legacy, mut legacy_peer) = pair();
    write_frame(
        &mut candidate_peer,
        &refusal(LEGACY, &pinned, ProtocolErrorCode::UnsupportedVersion),
    )
    .unwrap();
    write_frame(&mut legacy_peer, &connected(LEGACY, &replacement)).unwrap();

    let mut sockets = [candidate, legacy].into_iter();
    assert!(matches!(
        connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
            Ok(sockets.next().expect("at most two dials"))
        }),
        Err(ConnectError::ProofMismatch)
    ));
    request(&mut candidate_peer, OFFERED, &pinned);
    request(&mut legacy_peer, LEGACY, &pinned);
}

#[test]
fn uncertain_or_conflicting_responses_never_select_legacy() {
    let pinned = host("original");
    let other = host("replacement");
    let incomplete = host("");
    let unsupported = refusal(LEGACY, &pinned, ProtocolErrorCode::UnsupportedVersion);
    let mismatched_body = response(
        OFFERED,
        &pinned,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: other.clone(),
                resumed: Vec::new(),
            },
        },
    );
    let cases = [
        ServerEnvelope {
            request_id: Some(99),
            ..unsupported.clone()
        },
        ServerEnvelope {
            request_id: None,
            ..unsupported
        },
        refusal(LEGACY, &other, ProtocolErrorCode::UnsupportedVersion),
        refusal(LEGACY, &incomplete, ProtocolErrorCode::UnsupportedVersion),
        refusal(LEGACY - 1, &pinned, ProtocolErrorCode::UnsupportedVersion),
        refusal(OFFERED, &pinned, ProtocolErrorCode::UnsupportedVersion),
        refusal(LEGACY, &pinned, ProtocolErrorCode::PermissionDenied),
        response(
            LEGACY,
            &pinned,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::UnsupportedVersion,
                "retryable fixture refusal",
                true,
            )),
        ),
        connected(LEGACY, &pinned),
        mismatched_body,
        response(LEGACY, &pinned, ServerMessage::HostShuttingDown),
    ];
    for reply in cases {
        let (client, mut peer) = pair();
        write_frame(&mut peer, &reply).unwrap();
        let mut socket = Some(client);
        let result = connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
            Ok(socket.take().expect("do not retry an ambiguous reply"))
        });
        assert!(result.is_err(), "accepted invalid reply {reply:?}");
        request(&mut peer, OFFERED, &pinned);
    }
}

#[test]
fn a_permission_or_scope_refusal_in_the_offered_protocol_is_preserved() {
    let pinned = host("original");
    for code in [
        ProtocolErrorCode::PermissionDenied,
        ProtocolErrorCode::ProofMismatch,
        ProtocolErrorCode::NotAdmitted,
    ] {
        let (client, mut peer) = pair();
        write_frame(&mut peer, &refusal(OFFERED, &pinned, code)).unwrap();
        let mut socket = Some(client);
        assert!(matches!(
            connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
                Ok(socket.take().expect("do not retry a refusal"))
            }),
            Err(ConnectError::Refused(error)) if error.code == code
        ));
    }
}

#[test]
fn eof_timeout_and_invalid_frames_never_select_legacy() {
    let pinned = host("original");
    for bytes in [
        Vec::new(),
        vec![0],
        vec![0, 0, 0, 1, 0xFF],
        ((MAX_CONNECT_FRAME_BYTES + 1) as u32)
            .to_be_bytes()
            .to_vec(),
    ] {
        let (client, mut peer) = pair();
        peer.write_all(&bytes).unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut socket = Some(client);
        assert!(matches!(
            connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
                Ok(socket.take().expect("do not retry a failed transport"))
            }),
            Err(ConnectError::Closed | ConnectError::Frame(_))
        ));
    }

    let mut dials = 0;
    assert!(matches!(
        connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
            dials += 1;
            Err(io::Error::from(io::ErrorKind::TimedOut))
        }),
        Err(ConnectError::Dial(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    assert_eq!(dials, 1);
}

#[test]
fn a_partial_legacy_refusal_times_out_after_one_successful_dial() {
    let pinned = host("original");
    let (client, mut peer) = pair();
    let payload = postcard::to_allocvec(&refusal(
        LEGACY,
        &pinned,
        ProtocolErrorCode::UnsupportedVersion,
    ))
    .unwrap();
    peer.write_all(&(payload.len() as u32).to_be_bytes())
        .unwrap();
    peer.write_all(&payload[..payload.len() - 1]).unwrap();

    thread::scope(|scope| {
        let pin = &pinned;
        let (finished, result) = mpsc::sync_channel(1);
        scope.spawn(move || {
            let mut socket = Some(client);
            let mut dials = 0;
            let deadline = Instant::now() + Duration::from_secs(1);
            let outcome = connect(OFFERED, LEGACY, pin, deadline, |_| {
                dials += 1;
                socket
                    .take()
                    .ok_or_else(|| io::Error::other("unexpected fallback"))
            });
            finished.send((outcome, dials)).unwrap();
        });

        // Keep the peer open so the incomplete frame reaches the read
        // deadline. Close it if the worker fails to honor the deadline.
        let outcome = result.recv_timeout(Duration::from_secs(5));
        if outcome.is_err() {
            let _ = peer.shutdown(Shutdown::Both);
        }
        let (outcome, dials) = outcome.expect("Connect did not settle before the outer timeout");
        request(&mut peer, OFFERED, pin);
        assert_eq!(dials, 1);
        assert!(matches!(
            outcome,
            Err(ConnectError::Frame(FrameError::Io(error)))
                if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
        ));
    });
}

#[test]
fn a_legacy_refusal_with_trailing_bytes_never_selects_legacy() {
    let pinned = host("original");
    let (client, mut peer) = pair();
    let mut payload = postcard::to_allocvec(&refusal(
        LEGACY,
        &pinned,
        ProtocolErrorCode::UnsupportedVersion,
    ))
    .unwrap();
    payload.push(9);
    peer.write_all(&(payload.len() as u32).to_be_bytes())
        .unwrap();
    peer.write_all(&payload).unwrap();
    let mut socket = Some(client);
    assert!(matches!(
        connect(OFFERED, LEGACY, &pinned, original_budget(), |_| {
            Ok(socket.take().expect("do not retry a noncanonical refusal"))
        }),
        Err(ConnectError::InvalidReply)
    ));
}

#[test]
fn invalid_pin_versions_or_deadline_are_rejected_before_dialing() {
    let pinned = host("original");
    for (offered, legacy) in [(LEGACY, LEGACY), (LEGACY, OFFERED), (LEGACY, 0)] {
        assert!(matches!(
            connect(offered, legacy, &pinned, original_budget(), |_| panic!(
                "invalid versions"
            )),
            Err(ConnectError::InvalidVersions { .. })
        ));
    }
    assert!(matches!(
        connect(OFFERED, LEGACY, &host(""), original_budget(), |_| panic!(
            "incomplete pin"
        )),
        Err(ConnectError::IncompletePin)
    ));
    assert!(matches!(
        connect(OFFERED, LEGACY, &pinned, Instant::now(), |_| panic!(
            "expired deadline"
        )),
        Err(ConnectError::Deadline)
    ));
}
