use super::*;
use std::sync::mpsc;

// The peer sends a complete, valid Connected response a byte at a time, each
// within `interval`, rather than causing EOF or an invalid frame. It stops
// once the client has given up. A client whose deadline each byte renewed
// would read the whole frame and connect.
fn trickling_connected_peer(
    mut stream: UnixStream,
    interval: Duration,
    given_up: mpsc::Receiver<()>,
) -> thread::JoinHandle<()> {
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        assert_eq!(connect.version, PROTOCOL_VERSION);
        assert_eq!(connect.request_id, 1);
        assert_eq!(connect.proof, None);
        assert!(matches!(
            connect.request,
            ClientRequest::Connect {
                expected_host: None,
                ref resume,
            } if resume.is_empty()
        ));

        let expected = proof("session", "boot", "incarnation");
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &connected_envelope(1, expected.clone(), expected),
        )
        .unwrap();
        for byte in frame {
            if stream.write_all(&[byte]).is_err() {
                break;
            }
            if !matches!(
                given_up.recv_timeout(interval),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                break;
            }
        }
    })
}

/// Connect through a trickling peer and return how the handshake ended.
fn handshake_through_trickle(
    interval: Duration,
    connect: impl FnOnce(UnixStream) -> Result<ControlClient, ControlError> + Send + 'static,
) -> Result<(), ControlError> {
    let (stream, peer_stream) = UnixStream::pair().unwrap();
    let (give_up, given_up) = mpsc::channel();
    let peer = trickling_connected_peer(peer_stream, interval, given_up);
    let result = crate::test_timing::returns("the handshake", move || connect(stream).map(drop));
    let _ = give_up.send(());
    peer.join().unwrap();
    result
}

#[test]
fn default_handshake_deadline_bounds_a_progressing_partial_connected_frame() {
    // This exercises the real local default path, without changing device
    // selection. The ordinary budget is lowered so that waiting it out is
    // cheap; each byte still arrives well within it.
    assert!(!crate::device::is_remote());
    let budget = ordinary_budget::QUICK;
    match handshake_through_trickle(budget * 3 / 5, move |stream| {
        let _budget = ordinary_budget::quick();
        ControlClient::from_stream(stream)
    }) {
        Err(ControlError::ReplyTimeout { timeout, .. }) => assert!(timeout <= budget),
        Ok(()) => panic!(
            "default handshake must reject a progressing Connected frame after its original budget"
        ),
        Err(error) => panic!("expected the default handshake deadline, got {error}"),
    }
}

#[test]
fn explicit_handshake_deadline_is_not_renewed_by_partial_frame_progress() {
    let budget = Duration::from_millis(100);
    let result = handshake_through_trickle(Duration::from_millis(60), move |stream| {
        ControlClient::from_stream_with_deadline(stream, Instant::now() + budget)
    });
    match result {
        Err(ControlError::ReplyTimeout { timeout, .. }) => assert!(timeout <= budget),
        Ok(()) => {
            panic!("explicit handshake deadline must not renew on partial-frame progress")
        }
        Err(error) => panic!("expected the explicit handshake deadline, got {error}"),
    }
}

#[test]
fn reconnection_does_not_reuse_the_previous_daemons_capabilities() {
    use crate::terminal_ipc::capabilities::{Capabilities, Capability, read_hello};

    for acknowledge in [true, false] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let daemon = thread::spawn(move || {
            let hello =
                read_hello::<ClientEnvelope>(&mut peer, crate::terminal_ipc::MAX_FRAME_BYTES)
                    .unwrap()
                    .unwrap();
            assert!(
                hello
                    .capabilities
                    .unwrap()
                    .unwrap()
                    .contains(Capability::WorkspaceSequence)
            );
            let expected = proof("session", "boot", "incarnation");
            let connected =
                connected_envelope(hello.envelope.request_id, expected.clone(), expected);
            if acknowledge {
                write_frame(&mut peer, &Capabilities::supported().with_frame(connected)).unwrap();
            } else {
                write_frame(&mut peer, &connected).unwrap();
            }
        });
        let client = ControlClient::from_stream(stream).unwrap();
        assert_eq!(client.supports(Capability::WorkspaceSequence), acknowledge);
        daemon.join().unwrap();
    }
}

/// A daemon that says hello at once and answers each later request `held`
/// after reading it, as one with a stop or update waiting does.
fn peer_holding_requests(mut stream: UnixStream, held: Duration) -> thread::JoinHandle<()> {
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    thread::spawn(move || {
        let connect: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
        let expected = proof("session", "boot", "incarnation");
        write_frame(
            &mut stream,
            &connected_envelope(connect.request_id, expected.clone(), expected.clone()),
        )
        .unwrap();
        while let Ok(Some(request)) = read_frame::<ClientEnvelope>(&mut stream) {
            thread::sleep(held);
            let answer = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: expected.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            };
            // The client may have given up on it.
            if write_frame(&mut stream, &answer).is_err() {
                break;
            }
        }
    })
}

#[test]
fn the_first_request_shares_the_handshakes_deadline_and_no_other_does() {
    let _budget = ordinary_budget::quick();
    let budget = ordinary_budget::QUICK;
    let (stream, peer_stream) = UnixStream::pair().unwrap();
    let peer = peer_holding_requests(peer_stream, budget * 3 / 2);
    let mut client =
        ControlClient::from_stream_with_deadline(stream, Instant::now() + budget * 10).unwrap();
    let authority = Authority::session("held".into());

    client.authenticate(authority.clone()).unwrap();
    assert_eq!(client.stream.read_timeout().unwrap(), Some(budget));
    assert_eq!(client.stream.write_timeout().unwrap(), Some(budget));

    assert!(matches!(
        client.authenticate(authority),
        Err(ControlError::ReplyTimeout { .. })
    ));
    drop(client);
    peer.join().unwrap();
}

#[test]
fn a_first_request_never_gets_less_than_an_ordinary_one() {
    let _budget = ordinary_budget::quick();
    let (stream, peer_stream) = UnixStream::pair().unwrap();
    let peer = peer_holding_requests(peer_stream, ordinary_budget::QUICK / 2);
    let mut client = ControlClient::from_stream_with_deadline(
        stream,
        Instant::now() + ordinary_budget::QUICK / 4,
    )
    .unwrap();
    client
        .authenticate(Authority::session("held".into()))
        .unwrap();
    drop(client);
    peer.join().unwrap();
}

#[test]
fn a_busy_daemon_is_asked_again_only_until_the_deadline() {
    let busy = || {
        let error = crate::terminal_ipc::ProtocolError::daemon_busy();
        ControlError::Remote {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
        }
    };
    let mut asked = 0;
    let answer = while_busy(Instant::now() + IO_TIMEOUT, || {
        asked += 1;
        if asked < 3 { Err(busy()) } else { Ok(asked) }
    });
    assert_eq!(answer.unwrap(), 3);

    let mut asked = 0;
    let answer = while_busy(Instant::now(), || {
        asked += 1;
        Err::<(), _>(busy())
    });
    assert!(answer.unwrap_err().is_daemon_busy());
    assert_eq!(asked, 1);

    let mut asked = 0;
    let answer = while_busy(Instant::now() + IO_TIMEOUT, || {
        asked += 1;
        Err::<(), _>(ControlError::ConnectionClosed)
    });
    assert!(matches!(answer, Err(ControlError::ConnectionClosed)));
    assert_eq!(asked, 1);
}
