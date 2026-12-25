use super::*;
use crate::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
};
use std::{
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    sync::mpsc,
    thread::{self, JoinHandle},
};

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("receipt-fixture"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-host"),
    }
}

fn respond(peer: &mut UnixStream, request_id: u64, response: ServerResponse) {
    reply(peer, request_id, ServerMessage::Response { response });
}

fn reply(peer: &mut UnixStream, request_id: u64, message: ServerMessage) {
    write_frame(
        peer,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof(),
            message,
        },
    )
    .unwrap();
}

fn receive_read(peer: &mut UnixStream, receipt: Uuid) -> u64 {
    let frame: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(frame.proof, Some(proof()));
    assert_eq!(frame.request, ClientRequest::ReadChatClose { receipt });
    frame.request_id
}

fn bind(socket: &std::path::Path) -> UnixListener {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn handshake(listener: &UnixListener) -> UnixStream {
    let mut accept = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll borrows the live fixture listener for this call.
    assert_eq!(unsafe { libc::poll(&mut accept, 1, 5000) }, 1);
    assert_ne!(accept.revents & libc::POLLIN, 0);
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
    assert!(matches!(hello.request, ClientRequest::Connect { .. }));
    respond(
        &mut stream,
        hello.request_id,
        ServerResponse::Connected {
            proof: proof(),
            resumed: Vec::new(),
        },
    );
    stream
}

fn serve(
    socket: &std::path::Path,
    read: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> JoinHandle<UnixListener> {
    let listener = bind(socket);
    thread::spawn(move || {
        read(&mut handshake(&listener));
        listener
    })
}

fn finished(peer: JoinHandle<UnixListener>) {
    // Inspect the still-bound listener after the client call has returned.
    let listener = peer.join().unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn read(
    reader: &ReceiptReader,
    socket: &std::path::Path,
    receipt: Uuid,
) -> Result<ChatCloseOutcome, String> {
    reader
        .read(reader.connect_existing(Ok(socket.to_owned()))?, receipt)
        .map_err(ChatCloseConnectError::into_reason)
}

/// What the daemon would answer every time is told apart from what a later
/// read can get past, a daemon that is stopping included.
#[test]
fn only_a_lasting_refusal_ends_the_reads() {
    use crate::terminal::ipc::{DAEMON_DRAINING, ProtocolError, ProtocolErrorCode};
    for (code, message, retryable, lasts) in [
        (ProtocolErrorCode::Internal, "not allowed", false, true),
        (ProtocolErrorCode::Internal, "the disk is full", true, false),
        (
            ProtocolErrorCode::TerminalUnavailable,
            DAEMON_DRAINING,
            false,
            false,
        ),
    ] {
        let root = cagents::test_fixture::tempdir().unwrap();
        let socket = root.path().join("receipt.sock");
        let receipt = Uuid::new_v4();
        let peer = serve(&socket, move |peer| {
            let id = receive_read(peer, receipt);
            let error = ProtocolError::new(code, message, retryable);
            reply(peer, id, ServerMessage::Error(error));
        });
        let reader = ReceiptReader::default();
        let daemon = reader.connect_existing(Ok(socket.clone())).unwrap();
        let error = reader.read(daemon, receipt).unwrap_err();
        finished(peer);
        assert_eq!(
            matches!(error, ChatCloseConnectError::Refused(_)),
            lasts,
            "{error:?}"
        );
    }
}

#[test]
fn pending_reads_share_one_handshake_until_the_outcome_finishes() {
    let root = cagents::test_fixture::tempdir().unwrap();
    let socket = root.path().join("receipt.sock");
    let receipt = Uuid::new_v4();
    let outcomes = [
        ChatCloseOutcome::Pending,
        ChatCloseOutcome::Pending,
        ChatCloseOutcome::Finished(Ok(())),
    ];
    let served = outcomes.clone();
    let peer = serve(&socket, move |peer| {
        for outcome in served {
            let id = receive_read(peer, receipt);
            respond(peer, id, ServerResponse::ChatCloseOutcome(outcome));
        }
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    let reader = ReceiptReader::default();
    let answers = outcomes.map(|_| read(&reader, &socket, receipt));
    assert!(reader.take().is_none());
    finished(peer);
    assert_eq!(
        answers,
        [
            Ok(ChatCloseOutcome::Pending),
            Ok(ChatCloseOutcome::Pending),
            Ok(ChatCloseOutcome::Finished(Ok(()))),
        ]
    );
}

#[test]
fn an_endpoint_change_releases_the_pending_connection() {
    let root = cagents::test_fixture::tempdir().unwrap();
    let previous = root.path().join("previous.sock");
    let current = root.path().join("current.sock");
    let receipt = Uuid::new_v4();
    let previous_peer = serve(&previous, move |peer| {
        let id = receive_read(peer, receipt);
        respond(
            peer,
            id,
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Pending),
        );
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    let current_peer = serve(&current, move |peer| {
        let id = receive_read(peer, receipt);
        respond(
            peer,
            id,
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Finished(Ok(()))),
        );
    });
    let reader = ReceiptReader::default();
    assert_eq!(
        read(&reader, &previous, receipt),
        Ok(ChatCloseOutcome::Pending)
    );
    let answer = read(&reader, &current, receipt);
    finished(previous_peer);
    finished(current_peer);
    assert_eq!(answer, Ok(ChatCloseOutcome::Finished(Ok(()))));
}

#[test]
fn a_closed_pending_connection_is_replaced_at_the_same_endpoint() {
    let root = cagents::test_fixture::tempdir().unwrap();
    let socket = root.path().join("receipt.sock");
    let receipt = Uuid::new_v4();
    let listener = bind(&socket);
    let (closed, waiting) = mpsc::sync_channel(1);
    let peer = thread::spawn(move || {
        let mut first = handshake(&listener);
        let id = receive_read(&mut first, receipt);
        respond(
            &mut first,
            id,
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Pending),
        );
        // Shut the connection rather than only dropping it: another test
        // spawning a process can hold a forked copy of this descriptor until
        // its exec, and the reader would find the connection still quiet.
        first.shutdown(std::net::Shutdown::Both).unwrap();
        drop(first);
        closed.send(()).unwrap();

        let mut replacement = handshake(&listener);
        let id = receive_read(&mut replacement, receipt);
        respond(
            &mut replacement,
            id,
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Finished(Ok(()))),
        );
        assert!(
            read_frame::<ClientEnvelope>(&mut replacement)
                .unwrap()
                .is_none()
        );
        listener
    });
    let reader = ReceiptReader::default();
    assert_eq!(
        read(&reader, &socket, receipt),
        Ok(ChatCloseOutcome::Pending)
    );
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let answer = read(&reader, &socket, receipt);
    finished(peer);
    assert_eq!(answer, Ok(ChatCloseOutcome::Finished(Ok(()))));
    assert!(reader.take().is_none());
}

#[test]
fn a_lost_pending_read_returns_the_transport_error_without_redialing() {
    let root = cagents::test_fixture::tempdir().unwrap();
    let socket = root.path().join("receipt.sock");
    let receipt = Uuid::new_v4();
    let peer = serve(&socket, move |peer| {
        let id = receive_read(peer, receipt);
        respond(
            peer,
            id,
            ServerResponse::ChatCloseOutcome(ChatCloseOutcome::Pending),
        );
        receive_read(peer, receipt);
    });
    let reader = ReceiptReader::default();
    assert_eq!(
        read(&reader, &socket, receipt),
        Ok(ChatCloseOutcome::Pending)
    );
    let answer = read(&reader, &socket, receipt);
    finished(peer);
    assert_eq!(answer, Err(ControlError::ConnectionClosed.to_string()));
    assert!(reader.take().is_none());
}
