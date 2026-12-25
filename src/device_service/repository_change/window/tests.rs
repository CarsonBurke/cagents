use super::*;
use crate::{
    device_service::repository_change::Cancel,
    model::HostSessionProof,
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ServerEnvelope, ServerMessage, ServerResponse,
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
        let (client, stream) = UnixStream::pair().unwrap();
        let greeted = greeted.clone();
        let greeting = thread::spawn(move || {
            let _ = greeted.send(Peer::greet(stream, stops_changes));
        });
        let client = ControlClient::from_stream(client).map_err(|error| error.to_string());
        greeting.join().unwrap();
        client
    };
    (Arc::new(connect), peers)
}

impl Peer {
    fn greet(mut stream: UnixStream, stops_changes: bool) -> Self {
        stream.set_read_timeout(Some(SOON)).unwrap();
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
        Self {
            stream,
            codec: FrameCodec::new(MAX_FRAME_BYTES),
        }
    }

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

    fn refuse(&mut self, request_id: u64, code: ProtocolErrorCode) {
        let refusal = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof(),
            message: ServerMessage::Error(ProtocolError::new(code, "No.", false)),
        };
        write_frame(&mut self.stream, &refusal).unwrap();
    }
}

/// Asks for a change over `connect`, as a window whose every connection is
/// made by it.
fn change_over(connect: Connect, cancel: &CancellationToken) -> Result<String, Failure> {
    let to_cancel = Arc::clone(&connect);
    change_through("commit".into(), cancel, &*connect, to_cancel)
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
    let changing = thread::spawn(move || change_over(connect, &cancel));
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

/// The device goes on with a change whose window it lost, so only a refusal
/// says that nothing came of it.
#[test]
fn an_answer_that_never_comes_leaves_the_outcome_unknown() {
    let begin_uncancelled = || {
        let (connect, peers) = device(true);
        begin(connect, &peers, &CancellationToken::new())
    };
    let (changing, run, ..) = begin_uncancelled();
    drop(run);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));

    let (changing, mut run, id, _) = begin_uncancelled();
    run.answer(id, &Reply::Cancel(Cancel::Stopping));
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));

    let (changing, mut run, id, _) = begin_uncancelled();
    run.refuse(id, ProtocolErrorCode::Internal);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));

    let (changing, mut run, id, _) = begin_uncancelled();
    run.refuse(id, ProtocolErrorCode::InvalidRequest);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Failed(_))));
}

/// The device goes on with the change all the same, so it still has to be
/// told.
#[test]
fn a_cancel_outlives_the_connection_its_change_came_on() {
    let (connect, peers) = device(true);
    let cancel = CancellationToken::new();
    let (changing, run, _, operation) = begin(connect, &peers, &cancel);
    cancel.cancel();
    // The link goes with the cancel on its way.
    let undelivered = peers.recv_timeout(SOON).unwrap();
    drop(run);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));
    drop(undelivered);

    let mut stopping = peers.recv_timeout(SOON).unwrap();
    let (id, request) = stopping.request();
    assert_eq!(request, Request::Cancel { operation });
    stopping.answer(id, &Reply::Cancel(Cancel::Stopping));
}

/// Authenticating waits for a daemon that is about to close or update, which
/// waits for the change. An agent's session still proves which it is.
#[test]
fn only_a_session_authenticates_before_it_cancels() {
    let cancel = Request::Cancel {
        operation: Uuid::new_v4(),
    };
    let ask = |client: Result<ControlClient, String>| {
        client?
            .request_named_until(
                RepositoryChange(cancel.encode().unwrap()),
                Instant::now() + SOON,
            )
            .map_err(|error| error.to_string())
    };

    let (connect, peers) = device(true);
    let device = thread::spawn(move || {
        let mut peer = peers.recv_timeout(SOON).unwrap();
        let (id, request) = peer.request();
        peer.answer(id, &Reply::Cancel(Cancel::NotRunning));
        request
    });
    let reply = ask(device_service::connect_to_cancel(
        Authority::default(),
        false,
        || panic!("a person's window uses the device's usual connection"),
        || connect().map_err(Into::into),
        |error| error.to_string(),
    ));
    assert_eq!(
        Reply::decode(&reply.unwrap().unwrap()),
        Ok(Reply::Cancel(Cancel::NotRunning))
    );
    assert_eq!(device.join().unwrap(), cancel);

    let directory = tempfile::Builder::new().prefix("dv-").tempdir().unwrap();
    let socket = directory.path().join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let device = thread::spawn(move || {
        let mut peer = Peer::greet(listener.accept().unwrap().0, true);
        let Frame::Baseline(envelope) = peer.frame() else {
            panic!("a session cancels nothing before it authenticates");
        };
        peer.refuse(envelope.request_id, ProtocolErrorCode::PermissionDenied);
        envelope.request
    });
    let session = Authority::session("fixture-session".into());
    let refused = ask(device_service::connect_to_cancel(
        session.clone(),
        false,
        || Ok(socket),
        || panic!("a session never acts as the person"),
        |error| error.to_string(),
    ));
    assert!(refused.is_err());
    assert!(matches!(
        device.join().unwrap(),
        ClientRequest::Authenticate { authority } if authority == session
    ));
}

#[test]
fn an_older_device_is_asked_once_as_it_always_was() {
    let (connect, peers) = device(false);
    let cancel = CancellationToken::new();
    let changing = {
        let cancel = cancel.clone();
        thread::spawn(move || change_over(connect, &cancel))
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

    // It goes on without its window too.
    let (connect, peers) = device(false);
    let changing = thread::spawn(move || change_over(connect, &CancellationToken::new()));
    let mut peer = peers.recv_timeout(SOON).unwrap();
    assert!(matches!(peer.frame(), Frame::Baseline(_)));
    drop(peer);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));
}

#[test]
fn a_change_cancelled_first_is_never_sent() {
    let (connect, peers) = device(true);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        change_over(connect, &cancel),
        Err(Failure::Failed(_))
    ));
    assert!(peers.try_recv().is_err());
}

/// Sends a change that can't be stopped, and returns the device's end of it.
fn begin_whole() -> (Changing, Peer, u64) {
    let (connect, peers) = device(false);
    let changing = thread::spawn(move || whole_through(&mut connect().unwrap(), "discard".into()));
    let mut peer = peers.recv_timeout(SOON).unwrap();
    let Frame::Baseline(envelope) = peer.frame() else {
        panic!("every device knows this request");
    };
    assert!(matches!(
        &envelope.request,
        ClientRequest::DeviceOperation { operation: Operation::Repository(request) }
            if request == "discard"
    ));
    (changing, peer, envelope.request_id)
}

#[test]
fn only_a_devices_refusal_says_that_a_whole_change_was_not_made() {
    let (changing, peer, _) = begin_whole();
    drop(peer);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Unknown(_))));

    let (changing, mut peer, id) = begin_whole();
    peer.refuse(id, ProtocolErrorCode::InvalidRequest);
    assert!(matches!(changing.join().unwrap(), Err(Failure::Failed(_))));
}
