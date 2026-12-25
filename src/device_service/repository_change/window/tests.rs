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

const PLAN: &str = r#"{"request":{"repository":"/project","worktree":"/project/feature","branch":"feature","head_repository":{"host":"fixture.invalid","port":null,"owner":"owner","name":"repo"},"head_branch":"feature","head_branch_deleted":false,"expected_head":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","remote":"origin","tracking":"RemoteBranch"},"path":"/project/feature","local_head":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","disposition":"FastForward","notice":"notice","evidence":"evidence"}"#;
const RECEIPT: &str = r#"{"disposition":"FastForward","path":"/project/feature","branch":"feature","head":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","upstream":"origin/feature"}"#;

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
    device_supporting(stops_changes.then(Capabilities::supported))
}

fn device_supporting(capabilities: Option<Capabilities>) -> (Connect, mpsc::Receiver<Peer>) {
    let (greeted, peers) = mpsc::channel();
    let connect = move || {
        let (client, stream) = UnixStream::pair().unwrap();
        let greeted = greeted.clone();
        let greeting = thread::spawn(move || {
            let _ = greeted.send(Peer::greet(stream, capabilities));
        });
        let client = ControlClient::from_stream(client).map_err(|error| error.to_string());
        greeting.join().unwrap();
        client
    };
    (Arc::new(connect), peers)
}

impl Peer {
    fn greet(mut stream: UnixStream, capabilities: Option<Capabilities>) -> Self {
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
        if let Some(capabilities) = capabilities {
            write_frame(&mut stream, &capabilities.with_frame(welcome)).unwrap();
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
    change_through(Command("commit".into()), cancel, &*connect, to_cancel)
}

fn check_out_over(
    connect: Connect,
    cancel: &CancellationToken,
) -> Result<VerifiedPrCheckout, Failure> {
    let to_cancel = Arc::clone(&connect);
    change_through(Checkout(plan()), cancel, &*connect, to_cancel)
}

fn plan() -> ExistingPrCheckoutPlan {
    serde_json::from_str(PLAN).unwrap()
}

fn receipt() -> VerifiedPrCheckout {
    serde_json::from_str(RECEIPT).unwrap()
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
        let mut peer = Peer::greet(
            listener.accept().unwrap().0,
            Some(Capabilities::supported()),
        );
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

type CheckingOut = thread::JoinHandle<Result<VerifiedPrCheckout, Failure>>;

fn begin_checkout(
    cancel: &CancellationToken,
) -> (CheckingOut, mpsc::Receiver<Peer>, Peer, u64, Uuid) {
    let (connect, peers) = device(true);
    let cancel = cancel.clone();
    let checking_out = thread::spawn(move || check_out_over(connect, &cancel));
    let mut peer = peers.recv_timeout(SOON).unwrap();
    let (
        id,
        Request::CheckOut {
            operation,
            plan: asked,
        },
    ) = peer.request()
    else {
        panic!("expected the checkout itself first");
    };
    assert_eq!(*asked, plan());
    (checking_out, peers, peer, id, operation)
}

#[test]
fn cancelling_a_checkout_waits_for_what_became_of_it() {
    // It may have finished first, which the device then says.
    for finished in [false, true] {
        let cancel = CancellationToken::new();
        let (checking_out, peers, mut run, id, operation) = begin_checkout(&cancel);
        cancel.cancel();
        let mut stopping = peers.recv_timeout(SOON).unwrap();
        let (stop_id, request) = stopping.request();
        assert_eq!(request, Request::Cancel { operation });
        stopping.answer(stop_id, &Reply::Cancel(Cancel::Stopping));
        assert!(!checking_out.is_finished());
        if finished {
            run.answer(id, &Reply::CheckedOut(Box::new(receipt())));
            assert_eq!(checking_out.join().unwrap(), Ok(receipt()));
        } else {
            run.refuse(id, ProtocolErrorCode::InvalidRequest);
            assert_eq!(
                checking_out.join().unwrap(),
                Err(Failure::Failed("No.".into()))
            );
        }
    }
}

#[test]
fn a_checkout_whose_answer_is_lost_may_have_finished() {
    let cancel = CancellationToken::new();
    let (checking_out, _peers, run, ..) = begin_checkout(&cancel);
    cancel.cancel();
    drop(run);
    assert!(matches!(
        checking_out.join().unwrap(),
        Err(Failure::Unknown(_))
    ));
}

/// A device that predates cancelling checks out as it always did.
#[test]
fn an_older_device_is_asked_to_check_out_as_before() {
    let older = Capabilities::supported().without(Capability::RepositoryChange);
    let (connect, peers) = device_supporting(Some(older));
    let checking_out = thread::spawn(move || check_out_over(connect, &CancellationToken::new()));
    let mut peer = peers.recv_timeout(SOON).unwrap();
    let Frame::Named(frame) = peer.frame() else {
        panic!("expected the request the older device knows");
    };
    assert_eq!(frame.capability(), Some(WorktreeCreation::CAPABILITY));
    let WorktreeCreation(request) = frame.decode_payload().unwrap();
    assert_eq!(
        request,
        worktree_creation::Request::ReconcilePullRequest(Box::new(plan()))
            .encode()
            .unwrap()
    );
    let reply = worktree_creation::Reply::Reconciled(Box::new(receipt()))
        .encode()
        .unwrap();
    let reply = NamedEnvelope::new(
        PROTOCOL_VERSION,
        frame.request_id,
        proof(),
        WorktreeCreation::CAPABILITY,
        reply,
    )
    .unwrap();
    write_frame(&mut peer.stream, &reply.wire()).unwrap();
    assert_eq!(checking_out.join().unwrap(), Ok(receipt()));

    let (connect, _peers) = device(false);
    assert!(matches!(
        check_out_over(connect, &CancellationToken::new()),
        Err(Failure::Failed(reason)) if reason.contains(worktree_creation::CANNOT_CHECK_OUT)
    ));
}
