use super::*;
use crate::{
    device_service::repository_change::Cancel,
    model::HostSessionProof,
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation as _},
        read_frame, write_frame,
    },
};

const SOON: Duration = Duration::from_secs(20);

/// The device's end of one connection.
struct Peer {
    stream: UnixStream,
    codec: FrameCodec,
}

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: "session".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    }
}

/// A device whose every connection arrives at the receiver, greeted.
fn device(stops_changes: bool) -> (Connect, mpsc::Receiver<Peer>) {
    let (greeted, peers) = mpsc::channel();
    let connect = move || {
        let (client, mut stream) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(SOON)).unwrap();
        let greeted = greeted.clone();
        let greeting = thread::spawn(move || {
            let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            let welcome = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof(),
                        resumed: Vec::new(),
                    },
                },
            };
            if stops_changes {
                write_frame(&mut stream, &Capabilities::supported().with_frame(welcome)).unwrap();
            } else {
                write_frame(&mut stream, &welcome).unwrap();
            }
            let _ = greeted.send(Peer {
                stream,
                codec: FrameCodec::new(MAX_FRAME_BYTES),
            });
        });
        let client = ControlClient::from_stream(client).map_err(|error| error.to_string());
        greeting.join().unwrap();
        client
    };
    (Arc::new(connect), peers)
}

impl Peer {
    fn frame(&mut self) -> Frame<ClientEnvelope> {
        self.codec
            .read_decoding(&mut self.stream, Frame::<ClientEnvelope>::decode)
            .unwrap()
            .unwrap()
    }

    fn request(&mut self) -> (u64, Request) {
        let Frame::Named(frame) = self.frame() else {
            panic!("expected a change the device can stop");
        };
        assert_eq!(frame.capability(), Some(RepositoryChange::CAPABILITY));
        let RepositoryChange(request) = frame.decode_payload().unwrap();
        (frame.request_id, Request::decode(&request).unwrap())
    }

    fn answer(&mut self, request_id: u64, reply: &Reply) {
        let reply = NamedEnvelope::new(
            PROTOCOL_VERSION,
            request_id,
            proof(),
            RepositoryChange::CAPABILITY,
            reply.encode().unwrap(),
        )
        .unwrap();
        write_frame(&mut self.stream, &reply.wire()).unwrap();
    }
}

type Changing = thread::JoinHandle<Result<String, Failure>>;

/// Asks `connect`'s device for a change, and returns the connection it came
/// on, its request and its name.
fn begin(
    connect: Connect,
    peers: &mpsc::Receiver<Peer>,
    cancel: &CancellationToken,
) -> (Changing, Peer, u64, Uuid) {
    let cancel = cancel.clone();
    let changing = thread::spawn(move || change_through("commit".into(), &cancel, connect));
    let mut peer = peers.recv_timeout(SOON).unwrap();
    let (id, Request::Run { operation, request }) = peer.request() else {
        panic!("expected the change itself first");
    };
    assert_eq!(request, "commit");
    (changing, peer, id, operation)
}

#[test]
fn cancelling_reaches_the_device_and_waits_for_what_became_of_the_change() {
    let (connect, peers) = device(true);
    let cancel = CancellationToken::new();
    let (changing, mut run, id, operation) = begin(connect, &peers, &cancel);
    cancel.cancel();

    // The first attempt is lost with its connection.
    drop(peers.recv_timeout(SOON).unwrap());
    let mut stopping = peers.recv_timeout(SOON).unwrap();
    let (stop_id, request) = stopping.request();
    assert_eq!(request, Request::Cancel { operation });
    stopping.answer(stop_id, &Reply::Cancel(Cancel::Stopping));
    assert!(!changing.is_finished());

    run.answer(id, &Reply::Answered("stopped".into()));
    assert_eq!(changing.join().unwrap(), Ok("stopped".into()));
    assert!(
        peers.try_recv().is_err(),
        "once it is heard, it isn't asked again"
    );
}

#[test]
fn an_answer_that_never_comes_leaves_the_outcome_unknown_only_once_cancelled() {
    let (connect, peers) = device(true);
    let cancel = CancellationToken::new();
    let (changing, run, ..) = begin(connect, &peers, &cancel);
    drop(run);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Failed(_))));

    let (connect, peers) = device(true);
    let (changing, run, ..) = begin(connect, &peers, &cancel);
    cancel.cancel();
    let mut stopping = peers.recv_timeout(SOON).unwrap();
    let (id, _) = stopping.request();
    stopping.answer(id, &Reply::Cancel(Cancel::Stopping));
    drop(run);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));
}

#[test]
fn an_older_device_is_asked_once_as_it_always_was() {
    let (connect, peers) = device(false);
    let cancel = CancellationToken::new();
    let changing = {
        let cancel = cancel.clone();
        thread::spawn(move || change_through("commit".into(), &cancel, connect))
    };
    let mut peer = peers.recv_timeout(SOON).unwrap();
    let Frame::Baseline(envelope) = peer.frame() else {
        panic!("an older device can't read a named request");
    };
    assert!(matches!(
        &envelope.request,
        ClientRequest::DeviceOperation { operation: Operation::Repository(request) }
            if request == "commit"
    ));
    cancel.cancel();
    let reply = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(envelope.request_id),
        proof: proof(),
        message: ServerMessage::Response {
            response: ServerResponse::DeviceOperation {
                reply: device_service::Reply::Repository("committed".into()),
            },
        },
    };
    write_frame(&mut peer.stream, &reply).unwrap();
    assert_eq!(changing.join().unwrap(), Ok("committed".into()));
    assert!(peers.try_recv().is_err());
}

#[test]
fn a_change_cancelled_first_is_never_sent() {
    let (connect, peers) = device(true);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        change_through("commit".into(), &cancel, connect),
        Err(Failure::Failed(_))
    ));
    assert!(peers.try_recv().is_err());
}
