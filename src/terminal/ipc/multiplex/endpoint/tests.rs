use std::{
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{task::spawn_blocking, time::timeout};

use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId, TerminalId},
    terminal::ipc::{
        FrameCodec, PROTOCOL_VERSION,
        multiplex::{
            BULK_WINDOW, CONTROL_RESERVE, CONTROL_WINDOW, Codec, Frame, MAX_RECEIVE_BYTES,
            driver::{DriverError, LaneEvent},
        },
    },
};

const LEGACY: u16 = PROTOCOL_VERSION;
const OFFERED: u16 = LEGACY + 1;
const DEADLINE: Duration = Duration::from_secs(5);
const BULK_WINDOWS: usize = (MAX_RECEIVE_BYTES - CONTROL_RESERVE) / BULK_WINDOW as usize;

fn deadline() -> Instant {
    Instant::now() + DEADLINE
}

fn pinned() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("fixture"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("private socket"),
    }
}

fn reserve_bulk(budget: &ReceiveBudget, windows: usize) -> Flow {
    let mut flow = Flow::with_receive_budget(budget.clone());
    for id in 1..=windows {
        flow.register(StreamId::new(id as u32).unwrap(), Traffic::Bulk)
            .unwrap();
    }
    flow
}

fn reserve_all(budget: &ReceiveBudget) -> Flow {
    let mut flow = reserve_bulk(budget, BULK_WINDOWS);
    let control_windows = CONTROL_RESERVE / CONTROL_WINDOW as usize;
    for id in BULK_WINDOWS + 1..=BULK_WINDOWS + control_windows {
        flow.register(StreamId::new(id as u32).unwrap(), Traffic::Control)
            .unwrap();
    }
    flow
}

fn connected_reply(peer: &mut UnixStream, initial: ClientEnvelope, deadline: Instant) {
    assert_eq!(initial.proof, None);
    assert_eq!(
        initial.request,
        ClientRequest::Connect {
            expected_host: Some(pinned()),
            resume: Vec::new(),
        }
    );
    send_reply(
        peer,
        deadline,
        initial.version,
        &pinned(),
        initial.request_id,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: pinned(),
                resumed: Vec::new(),
            },
        },
        &[],
    )
    .unwrap();
}

#[tokio::test]
async fn admitted_socket_carries_unary_and_update_traffic_under_the_same_scope() {
    timeout(DEADLINE * 2, async {
        let (client, server) = UnixStream::pair().unwrap();
        let budget = deadline();
        let server = spawn_blocking(move || {
            accept(
                server,
                Some(OFFERED),
                LEGACY,
                &pinned(),
                ReceiveBudget::default(),
                budget,
                |peer, authority, _| {
                    assert_eq!(authority, Authority::session("fixture-scope".into()));
                    assert_eq!(peer.credentials.uid, crate::daemon::current_uid());
                    Ok(peer.credentials.pid)
                },
            )
        });
        let attempts = Arc::new(AtomicUsize::new(0));
        let client_attempts = Arc::clone(&attempts);
        let client = spawn_blocking(move || {
            let mut socket = Some(client);
            connect(
                OFFERED,
                LEGACY,
                &pinned(),
                Authority::session("fixture-scope".into()),
                ReceiveBudget::default(),
                budget,
                |_| {
                    client_attempts.fetch_add(1, Ordering::Relaxed);
                    Ok(socket.take().expect("one dial"))
                },
            )
        });

        let ServerEndpoint::Mux(server) = server.await.unwrap().unwrap() else {
            panic!("expected mux admission");
        };
        let ClientEndpoint::Mux(client) = client.await.unwrap().unwrap() else {
            panic!("expected the same socket to switch");
        };
        let mut server = server.into_session(BufferBudget::default()).unwrap();
        let mut client = client.into_session(BufferBudget::default()).unwrap();
        let client_driver = tokio::spawn(client.driver.run());
        let server_driver = tokio::spawn(server.driver.run());

        let status = client.lanes.remove(&CONTROL).unwrap();
        let status_service = server.lanes.remove(&CONTROL).unwrap();
        let mut updates = client.lanes.remove(&UPDATES).unwrap();
        let update_publisher = server.lanes.remove(&UPDATES).unwrap();
        let status_call = client.carrier.call(
            status,
            NonZeroU64::new(7).unwrap(),
            ClientRequest::BuildInfo,
        );
        let serve_status = async {
            assert_eq!(server.scope, std::process::id());
            let request = server.carrier.accept(status_service).await.unwrap();
            assert_eq!(request.request(), &ClientRequest::BuildInfo);
            request
                .reply(Ok(ServerResponse::BuildInfo {
                    version: "fixture".into(),
                }))
                .await
                .unwrap();
        };
        let send_updates = async {
            update_publisher.queue(b"first update").await.unwrap();
            update_publisher.queue(b"second update").await.unwrap();
        };
        let observe = async {
            for update in [b"first update".as_slice(), b"second update".as_slice()] {
                let Some(LaneEvent::Data(chunk)) = updates.receive().await else {
                    panic!("the unary reply displaced an update");
                };
                assert_eq!(chunk.bytes(), update);
            }
        };
        let (status, (), (), ()) = tokio::join!(status_call, serve_status, send_updates, observe);
        assert_eq!(
            status.unwrap(),
            ServerResponse::BuildInfo {
                version: "fixture".into()
            }
        );

        let input = ClientRequest::Input {
            terminal_id: TerminalId::new(),
            bytes: b"one input".to_vec(),
        };
        let input_lane = client.lanes.remove(&BULK).unwrap();
        let input_service = server.lanes.remove(&BULK).unwrap();
        let delivered = AtomicUsize::new(0);
        let send_input =
            client
                .carrier
                .call(input_lane, NonZeroU64::new(8).unwrap(), input.clone());
        let lose_reply = async {
            let accepted = server.carrier.accept(input_service).await.unwrap();
            assert_eq!(accepted.request(), &input);
            delivered.fetch_add(1, Ordering::Relaxed);
            server_driver.abort();
            assert!(server_driver.await.unwrap_err().is_cancelled());
        };
        let (outcome, ()) = tokio::join!(send_input, lose_reply);
        assert!(matches!(outcome, Err(CarrierError::Interrupted)));
        assert_eq!(delivered.load(Ordering::Relaxed), 1);
        assert_eq!(attempts.load(Ordering::Relaxed), 1);

        drop((client.lanes, updates, server.lanes, update_publisher));
        let _ = client_driver.await;
    })
    .await
    .expect("bilateral mux session stalled");
}

#[test]
fn an_old_client_keeps_its_ordinary_first_envelope_on_an_opt_in_server() {
    let (mut client, server) = UnixStream::pair().unwrap();
    let budget = deadline();
    let first = ClientEnvelope {
        version: LEGACY,
        request_id: 1,
        proof: None,
        request: ClientRequest::Connect {
            expected_host: None,
            resume: Vec::new(),
        },
    };
    send(
        &mut client,
        budget,
        LEGACY,
        MAX_CLIENT_FRAME_BYTES,
        &first,
        &[],
    )
    .unwrap();
    let ServerEndpoint::Legacy(legacy) = accept::<()>(
        server,
        Some(OFFERED),
        LEGACY,
        &pinned(),
        ReceiveBudget::default(),
        budget,
        |_, _, _| panic!("the ordinary handler still owns legacy authentication"),
    )
    .unwrap() else {
        panic!("the existing client must stay ordinary");
    };
    assert_eq!(legacy.first, first);
    assert_eq!(legacy.peer.credentials.uid, crate::daemon::current_uid());
}

fn legacy_auth_reply(
    first_server: UnixStream,
    next_server: UnixStream,
    budget: Instant,
    auth_reply: ServerMessage,
) -> UnixStream {
    let first = accept::<()>(
        first_server,
        None,
        LEGACY,
        &pinned(),
        ReceiveBudget::default(),
        budget,
        |_, _, _| panic!("old peer never enters mux admission"),
    );
    assert!(matches!(
        first,
        Err(EndpointError::Refused(error)) if error.code == ProtocolErrorCode::UnsupportedVersion
    ));
    let ServerEndpoint::Legacy(LegacySocket {
        mut stream, first, ..
    }) = accept::<()>(
        next_server,
        None,
        LEGACY,
        &pinned(),
        ReceiveBudget::default(),
        budget,
        |_, _, _| panic!("old peer never enters mux admission"),
    )
    .unwrap()
    else {
        panic!("the matching legacy stream must stay ordinary");
    };
    connected_reply(&mut stream, first, budget);
    let (auth, suffix): (ClientEnvelope, _) =
        receive(&mut stream, budget, LEGACY, MAX_AUTH_FRAME_BYTES).unwrap();
    assert_eq!(auth.version, LEGACY);
    assert_eq!(auth.request_id, 2);
    assert_eq!(auth.proof, Some(pinned()));
    assert_eq!(
        auth.request,
        ClientRequest::Authenticate {
            authority: Authority::session("fixture-scope".into())
        }
    );
    assert!(suffix == Suffix::Ordinary);
    send_reply(
        &mut stream,
        budget,
        LEGACY,
        &pinned(),
        auth.request_id,
        auth_reply,
        &[],
    )
    .unwrap();
    stream
}

#[test]
fn exact_old_version_refusal_keeps_a_fresh_connection_on_ordinary_ipc() {
    let (first_client, first_server) = UnixStream::pair().unwrap();
    let (next_client, next_server) = UnixStream::pair().unwrap();
    let budget = deadline();
    std::thread::scope(|scope| {
        let host = scope.spawn(move || {
            let mut stream = legacy_auth_reply(
                first_server,
                next_server,
                budget,
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
            );
            let (request, suffix): (ClientEnvelope, _) =
                receive(&mut stream, budget, LEGACY, MAX_AUTH_FRAME_BYTES).unwrap();
            assert_eq!(request.version, LEGACY);
            assert_eq!(request.request_id, 3);
            assert_eq!(request.proof, Some(pinned()));
            assert_eq!(request.request, ClientRequest::BuildInfo);
            assert!(suffix == Suffix::Ordinary);
            send_reply(
                &mut stream,
                budget,
                LEGACY,
                &pinned(),
                request.request_id,
                ServerMessage::Response {
                    response: ServerResponse::BuildInfo {
                        version: "legacy".into(),
                    },
                },
                &[],
            )
            .unwrap();
        });
        let mut attempts = 0;
        let mut sockets = [first_client, next_client].into_iter();
        let ClientEndpoint::Legacy(mut selected) = connect(
            OFFERED,
            LEGACY,
            &pinned(),
            Authority::session("fixture-scope".into()),
            ReceiveBudget::default(),
            budget,
            |_| {
                attempts += 1;
                Ok(sockets.next().expect("one old-peer retry"))
            },
        )
        .unwrap() else {
            panic!("a legacy reply must keep ordinary IPC");
        };
        assert_eq!(attempts, 2);
        send(
            &mut selected.stream,
            budget,
            selected.protocol,
            MAX_AUTH_FRAME_BYTES,
            &ClientEnvelope {
                version: selected.protocol,
                request_id: selected.next_request_id,
                proof: Some(selected.proof),
                request: ClientRequest::BuildInfo,
            },
            &[],
        )
        .unwrap();
        let (reply, suffix): (ServerEnvelope, _) =
            receive(&mut selected.stream, budget, LEGACY, MAX_AUTH_FRAME_BYTES).unwrap();
        assert!(suffix == Suffix::Ordinary);
        assert!(matches!(reply.message, ServerMessage::Response {
            response: ServerResponse::BuildInfo { version } } if version == "legacy"
        ));
        host.join().unwrap();
    });
}

#[test]
fn a_legacy_auth_refusal_never_exposes_an_ordinary_socket() {
    let (first_client, first_server) = UnixStream::pair().unwrap();
    let (next_client, next_server) = UnixStream::pair().unwrap();
    let budget = deadline();
    let refusal = ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        "fixture scope refusal",
        false,
    );
    std::thread::scope(|scope| {
        let server_refusal = refusal.clone();
        let host = scope.spawn(move || {
            let mut stream = legacy_auth_reply(
                first_server,
                next_server,
                budget,
                ServerMessage::Error(server_refusal),
            );
            assert_eq!(
                DeadlineReader::new(&mut stream, budget)
                    .read(&mut [0])
                    .unwrap(),
                0
            );
        });
        let mut sockets = [first_client, next_client].into_iter();
        assert!(matches!(
            connect(OFFERED, LEGACY, &pinned(), Authority::session("fixture-scope".into()),
                ReceiveBudget::default(), budget, |_| Ok(sockets.next().expect("one old-peer retry"))),
            Err(EndpointError::Refused(error)) if error == refusal
        ));
        host.join().unwrap();
    });
}

#[test]
fn an_ordinary_auth_acceptance_cannot_start_mux_even_at_the_offered_version() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let budget = deadline();
    std::thread::scope(|scope| {
        let old = scope.spawn(move || {
            let (first, _): (ClientEnvelope, _) =
                receive(&mut peer, budget, OFFERED, MAX_AUTH_FRAME_BYTES).unwrap();
            connected_reply(&mut peer, first, budget);
            // This is the ordinary daemon parser. The marker is outside
            // Authenticate's body, which the legacy parser still reads.
            let auth: ClientEnvelope = FrameCodec::new(MAX_AUTH_FRAME_BYTES)
                .read(&mut DeadlineReader::new(&mut peer, budget))
                .unwrap()
                .unwrap();
            assert!(matches!(auth.request, ClientRequest::Authenticate { .. }));
            assert_eq!(auth.proof, Some(pinned()));
            send_reply(
                &mut peer,
                budget,
                OFFERED,
                &pinned(),
                auth.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
                &[],
            )
            .unwrap();
            assert_eq!(
                DeadlineReader::new(&mut peer, budget)
                    .read(&mut [0])
                    .unwrap(),
                0
            );
        });
        let mut socket = Some(client);
        assert!(matches!(
            connect(
                OFFERED,
                LEGACY,
                &pinned(),
                Authority::default(),
                ReceiveBudget::default(),
                budget,
                |_| Ok(socket
                    .take()
                    .expect("no downgrade on absent acceptance marker"))
            ),
            Err(EndpointError::Capability)
        ));
        old.join().unwrap();
    });
}

#[test]
fn authentication_refusal_cannot_retry_a_legacy_connection() {
    for code in [
        ProtocolErrorCode::PermissionDenied,
        ProtocolErrorCode::UnsupportedVersion,
    ] {
        let (client, peer) = UnixStream::pair().unwrap();
        let budget = deadline();
        let host_budget = ReceiveBudget::default();
        let _held = reserve_all(&host_budget);
        std::thread::scope(|scope| {
            let host = scope.spawn(move || {
                assert!(matches!(
                    accept::<()>(peer, Some(OFFERED), LEGACY, &pinned(), host_budget, budget,
                        |_, _, _| Err(ProtocolError::new(code, "fixture scope refusal", false))),
                    Err(EndpointError::Refused(error)) if error.code == code
                ));
            });
            let mut socket = Some(client);
            assert!(matches!(
                connect(OFFERED, LEGACY, &pinned(), Authority::default(), ReceiveBudget::default(), budget,
                    |_| Ok(socket.take().expect("no downgrade after Connect"))),
                Err(EndpointError::Refused(error)) if error.code == code
            ));
            host.join().unwrap();
        });
    }
}

#[test]
fn server_without_control_capacity_refuses_before_sending_any_selection() {
    let (client, peer) = UnixStream::pair().unwrap();
    let deadline = deadline();
    let budget = ReceiveBudget::default();
    let prior = reserve_all(&budget);
    std::thread::scope(|scope| {
        let host = scope.spawn(move || {
            assert!(matches!(
                accept(
                    peer,
                    Some(OFFERED),
                    LEGACY,
                    &pinned(),
                    budget,
                    deadline,
                    |_, _, _| Ok(())
                ),
                Err(EndpointError::Flow(FlowError::ReceiveLimit))
            ));
        });
        let mut socket = Some(client);
        assert!(matches!(
            connect(OFFERED, LEGACY, &pinned(), Authority::default(), ReceiveBudget::default(), deadline,
                |_| Ok(socket.take().expect("busy mux admission is not a version refusal"))),
            Err(EndpointError::Refused(error)) if error.code == ProtocolErrorCode::QueueFull && error.retryable
        ));
        host.join().unwrap();
    });
    drop(prior);
}

async fn authenticated_pair(
    client_budget: ReceiveBudget,
    host_budget: ReceiveBudget,
) -> (AdmittedSocket, AdmittedSocket) {
    let (client, host) = UnixStream::pair().unwrap();
    let budget = deadline();
    let host = spawn_blocking(move || {
        accept(
            host,
            Some(OFFERED),
            LEGACY,
            &pinned(),
            host_budget,
            budget,
            |peer, authority, _| {
                assert_eq!(peer.credentials.uid, crate::daemon::current_uid());
                assert_eq!(authority, Authority::session("fixture-scope".into()));
                Ok(())
            },
        )
    });
    let client = spawn_blocking(move || {
        let mut socket = Some(client);
        connect(
            OFFERED,
            LEGACY,
            &pinned(),
            Authority::session("fixture-scope".into()),
            client_budget,
            budget,
            |_| Ok(socket.take().expect("one authenticated socket")),
        )
    });
    let ClientEndpoint::Mux(client) = client.await.unwrap().unwrap() else {
        panic!("expected a provisioned mux client");
    };
    let ServerEndpoint::Mux(host) = host.await.unwrap().unwrap() else {
        panic!("expected a provisioned mux host");
    };
    (client, host)
}

#[tokio::test]
async fn fresh_control_reconnects_when_either_endpoint_holds_old_bulk_credit() {
    timeout(DEADLINE * 3, async {
        for pressure_on_client in [true, false] {
            let client_budget = ReceiveBudget::default();
            let host_budget = ReceiveBudget::default();
            let pressured = if pressure_on_client {
                &client_budget
            } else {
                &host_budget
            };
            // Leave room for the first full session. Its retired bulk grant
            // will prevent another full layout, with capacity for control.
            let _prior = reserve_bulk(pressured, BULK_WINDOWS - 2);
            let (client, host) =
                authenticated_pair(client_budget.clone(), host_budget.clone()).await;
            let mut client = client.into_session(BufferBudget::default()).unwrap();
            let mut host = host.into_session(BufferBudget::default()).unwrap();
            let old_client = tokio::spawn(client.driver.run());
            let old_host = tokio::spawn(host.driver.run());
            let (sender, receiver) = if pressure_on_client {
                (&host.lanes[&BULK], client.lanes.get_mut(&BULK).unwrap())
            } else {
                (&client.lanes[&BULK], host.lanes.get_mut(&BULK).unwrap())
            };
            sender.queue(b"old bulk").await.unwrap();
            let Some(LaneEvent::Data(retained)) = receiver.receive().await else {
                panic!("the original full layout did not carry bulk data");
            };
            old_host.abort();
            assert!(old_host.await.unwrap_err().is_cancelled());
            let old_result = old_client.await.unwrap();
            assert!(matches!(
                old_result,
                Err(DriverError::Disconnected | DriverError::Io(_))
            ));
            drop((client.lanes, host.lanes));

            let retained_bytes = (BULK_WINDOWS - 1) * BULK_WINDOW as usize;
            assert_eq!(pressured.0.load(Ordering::Relaxed), retained_bytes);
            assert!(matches!(
                prepare_flow(pressured.clone(), LanePlan::Full),
                Err(FlowError::ReceiveLimit)
            ));

            let (client, host) =
                authenticated_pair(client_budget.clone(), host_budget.clone()).await;
            let mut client = client.into_session(BufferBudget::default()).unwrap();
            let mut host = host.into_session(BufferBudget::default()).unwrap();
            assert!(client.lanes.keys().copied().eq([CONTROL, UPDATES]));
            assert!(host.lanes.keys().copied().eq([CONTROL, UPDATES]));
            for (is_client, budget) in [(true, &client_budget), (false, &host_budget)] {
                let old = if is_client == pressure_on_client {
                    retained_bytes
                } else {
                    0
                };
                assert_eq!(
                    budget.0.load(Ordering::Relaxed),
                    old + 2 * CONTROL_WINDOW as usize
                );
            }

            let client_driver = tokio::spawn(client.driver.run());
            let host_driver = tokio::spawn(host.driver.run());
            let request = client.carrier.call(
                client.lanes.remove(&CONTROL).unwrap(),
                NonZeroU64::new(3).unwrap(),
                ClientRequest::BuildInfo,
            );
            let incoming = host.lanes.remove(&CONTROL).unwrap();
            let serve = async {
                let accepted = host.carrier.accept(incoming).await.unwrap();
                assert_eq!(accepted.request(), &ClientRequest::BuildInfo);
                accepted
                    .reply(Ok(ServerResponse::BuildInfo {
                        version: "fresh".into(),
                    }))
                    .await
                    .unwrap();
            };
            let (response, ()) = tokio::join!(request, serve);
            assert_eq!(
                response.unwrap(),
                ServerResponse::BuildInfo {
                    version: "fresh".into()
                }
            );
            drop((client.lanes, host.lanes));
            let _ = client_driver.await.unwrap();
            let _ = host_driver.await.unwrap();

            assert_eq!(retained.bytes(), b"old bulk");
            assert_eq!(pressured.0.load(Ordering::Relaxed), retained_bytes);
            drop(retained);
            assert_eq!(
                pressured.0.load(Ordering::Relaxed),
                retained_bytes - BULK_WINDOW as usize
            );
        }
    })
    .await
    .expect("old bulk credit prevented fresh control on a mutually admitted layout");
}

#[test]
fn a_control_only_offer_rejects_a_full_or_inexact_ack() {
    let receive_budget = ReceiveBudget::default();
    let _prior = reserve_bulk(&receive_budget, BULK_WINDOWS);
    for trailer in [
        FULL_MARKER,
        FLEXIBLE_MARKER,
        b"cagents-mux/1/control-only-extra",
    ] {
        let (client, mut peer) = UnixStream::pair().unwrap();
        let deadline = deadline();
        std::thread::scope(|scope| {
            let host = scope.spawn(move || {
                let (first, _): (ClientEnvelope, _) =
                    receive(&mut peer, deadline, OFFERED, MAX_AUTH_FRAME_BYTES).unwrap();
                connected_reply(&mut peer, first, deadline);
                let (auth, offer): (ClientEnvelope, _) =
                    receive(&mut peer, deadline, OFFERED, MAX_AUTH_FRAME_BYTES).unwrap();
                assert!(offer == Suffix::Exact(LanePlan::ControlOnly));
                send_reply(
                    &mut peer,
                    deadline,
                    OFFERED,
                    &pinned(),
                    auth.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::Accepted,
                    },
                    trailer,
                )
                .unwrap();
                assert_eq!(
                    DeadlineReader::new(&mut peer, deadline)
                        .read(&mut [0])
                        .unwrap(),
                    0
                );
            });
            let mut socket = Some(client);
            assert!(matches!(
                connect(
                    OFFERED,
                    LEGACY,
                    &pinned(),
                    Authority::default(),
                    receive_budget.clone(),
                    deadline,
                    |_| Ok(socket.take().expect("an incompatible ack cannot retry"))
                ),
                Err(EndpointError::Capability)
            ));
            host.join().unwrap();
        });
        assert_eq!(
            receive_budget.0.load(Ordering::Relaxed),
            BULK_WINDOWS * BULK_WINDOW as usize
        );
    }
}

#[tokio::test]
async fn the_first_mux_frame_remains_in_the_socket_after_the_exact_ack_read() {
    timeout(DEADLINE * 2, async {
        let (client, mut server) = UnixStream::pair().unwrap();
        let deadline = deadline();
        let host = spawn_blocking(move || {
            let (first, _): (ClientEnvelope, _) =
                receive(&mut server, deadline, OFFERED, MAX_AUTH_FRAME_BYTES).unwrap();
            connected_reply(&mut server, first, deadline);
            let (auth, offer): (ClientEnvelope, _) =
                receive(&mut server, deadline, OFFERED, MAX_AUTH_FRAME_BYTES).unwrap();
            assert!(offer == Suffix::Flexible);
            send_reply(
                &mut server,
                deadline,
                OFFERED,
                &pinned(),
                auth.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Accepted,
                },
                CONTROL_MARKER,
            )
            .unwrap();
            Codec::default()
                .write(
                    &mut server,
                    &Frame::Data {
                        stream: UPDATES,
                        bytes: b"first mux frame".to_vec(),
                    },
                )
                .unwrap();
            server
        });
        let client = spawn_blocking(move || {
            let mut socket = Some(client);
            connect(
                OFFERED,
                LEGACY,
                &pinned(),
                Authority::default(),
                ReceiveBudget::default(),
                deadline,
                |_| Ok(socket.take().expect("one authenticated socket")),
            )
        });
        let server = host.await.unwrap();
        let ClientEndpoint::Mux(admitted) = client.await.unwrap().unwrap() else {
            panic!("an exact control acknowledgment must switch to mux");
        };
        let mut session = admitted.into_session(BufferBudget::default()).unwrap();
        assert!(session.lanes.keys().copied().eq([CONTROL, UPDATES]));
        let handle = tokio::spawn(session.driver.run());
        let Some(LaneEvent::Data(chunk)) = session.lanes.get_mut(&UPDATES).unwrap().receive().await
        else {
            panic!("the first mux packet was lost during cutover");
        };
        assert_eq!(chunk.bytes(), b"first mux frame");
        drop((chunk, session.lanes));
        let _ = handle.await;
        drop(server);
    })
    .await
    .expect("read-ahead left the socket waiting for the first mux packet");
}
