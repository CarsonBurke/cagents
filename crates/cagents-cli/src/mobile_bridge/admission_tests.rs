//! What a bridge serves its phone, as the daemon says the person allowed.

use std::{
    io::BufReader,
    os::unix::net::{UnixListener, UnixStream},
    time::Duration,
};

use cagents::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal::ipc::{
        ClientEnvelope, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError,
        ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation},
        read_frame, write_frame,
    },
};

use super::*;

const PATIENCE: Duration = Duration::from_secs(10);

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("fixture-session"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-daemon"),
    }
}

/// The next connection to a daemon offering `offer`, past its handshake.
fn connected(listener: &UnixListener, offer: Capabilities) -> UnixStream {
    let (mut wire, _) = listener.accept().unwrap();
    wire.set_read_timeout(Some(PATIENCE)).unwrap();
    let hello = read_frame::<ClientEnvelope>(&mut wire).unwrap().unwrap();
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
    write_frame(&mut wire, &offer.with_frame(welcome)).unwrap();
    wire
}

/// Answers the bridge's one question on `wire`, returning it.
fn answer(wire: &mut UnixStream, answer: Result<access::Reply, ProtocolError>) -> access::Request {
    let Frame::Named(request) = FrameCodec::new(MAX_FRAME_BYTES)
        .read_decoding(&mut *wire, Frame::<ClientEnvelope>::decode)
        .unwrap()
        .expect("a question")
    else {
        panic!("expected a named request");
    };
    assert_eq!(request.capability(), Some(access::Request::CAPABILITY));
    match answer {
        Ok(reply) => {
            let reply = NamedEnvelope::new(
                PROTOCOL_VERSION,
                request.request_id,
                proof(),
                access::Request::CAPABILITY,
                reply,
            )
            .unwrap();
            write_frame(wire, &reply.wire()).unwrap();
        }
        Err(error) => write_frame(
            wire,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof: proof(),
                message: ServerMessage::Error(error),
            },
        )
        .unwrap(),
    }
    request.decode_payload().unwrap()
}

/// A bridge serving `claim` to a phone, whose end this is.
struct Phone {
    root: tempfile::TempDir,
    listener: UnixListener,
    line: UnixStream,
    told: Lines,
    ended: Receiver<()>,
    served: thread::JoinHandle<Result<(), String>>,
}

impl Phone {
    fn connects(claim: Claim) -> Self {
        Self::connects_with(claim, || None)
    }

    /// Connects while `computers` are those that let it in.
    fn connects_with(
        claim: Claim,
        computers: impl FnMut() -> Option<Vec<api::IntroducedComputer>> + Send + 'static,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon");
        let listener = UnixListener::bind(&socket).unwrap();
        let (mut line, bridge_end) = UnixStream::pair().unwrap();
        let (outbox, told) = Outbox::new();
        let (end, ended) = mpsc::channel();
        let served = thread::spawn(move || {
            let mut input = BufReader::new(bridge_end);
            serve(
                &socket,
                Caller { claim, ssh: None },
                computers,
                &mut input,
                &outbox,
                Arc::default(),
                move || end.send(()).unwrap(),
            )
        });
        line.write_all(
            b"{\"type\":\"hello\",\"api_min\":1,\"api_max\":1,\
              \"client\":{\"name\":\"fixture\",\"version\":\"1\"}}\n",
        )
        .unwrap();
        Self {
            root,
            listener,
            line,
            told,
            ended,
            served,
        }
    }

    fn told(&self) -> api::ServerLine {
        match self.told.outgoing.recv_timeout(PATIENCE).unwrap() {
            Outgoing::Line(line) => *line,
            _ => panic!("expected a line for the phone"),
        }
    }

    fn hangs_up(self) -> Result<(), String> {
        drop(self.line);
        let served = self.served.join().unwrap();
        drop((self.listener, self.root));
        served
    }
}

fn named() -> Claim {
    Claim::Phone("SHA256:phone".into())
}

#[test]
fn a_phone_nobody_allowed_is_told_so_and_served_nothing() {
    let phone = Phone::connects(named());
    let mut lease = connected(&phone.listener, Capabilities::supported());
    let refusal = ProtocolError::new(
        ProtocolErrorCode::PermissionDenied,
        "This phone isn't allowed on this computer.",
        false,
    );
    assert_eq!(
        answer(&mut lease, Err(refusal)),
        access::Request::Connect { claim: named() }
    );
    let api::ServerLine::Error { id: None, error } = phone.told() else {
        panic!("expected a refusal");
    };
    assert_eq!(error.code, api::ErrorCode::NotAllowed);
    assert_eq!(error.message, "This phone isn't allowed on this computer.");
    // It ends there, without a welcome or another word to the daemon.
    assert!(phone.told.outgoing.recv_timeout(PATIENCE).is_err());
    phone.listener.set_nonblocking(true).unwrap();
    assert!(phone.listener.accept().is_err());
    assert_eq!(phone.hangs_up(), Ok(()));
}

#[test]
fn a_phone_is_served_what_the_person_allowed_until_the_daemon_ends_it() {
    let phone = Phone::connects(Claim::Unnamed(Allowed::asked()));
    let mut lease = connected(&phone.listener, Capabilities::supported());
    // Less than its line says.
    answer(&mut lease, Ok(access::Reply::Connected(Allowed::follow())));
    let _control = connected(&phone.listener, Capabilities::supported());
    let api::ServerLine::Welcome(welcome) = phone.told() else {
        panic!("expected a welcome");
    };
    assert_eq!(
        welcome.withheld,
        [
            api::Feature::StartWork,
            api::Feature::Publish,
            api::Feature::Merge,
            api::Feature::Pictures
        ]
    );
    assert!(phone.ended.try_recv().is_err());

    drop(lease);
    assert!(matches!(
        phone.told(),
        api::ServerLine::Event(api::Event::Closing { .. })
    ));
    // Whether or not the phone hangs up.
    phone.ended.recv_timeout(PATIENCE).unwrap();
    assert_eq!(phone.hangs_up(), Ok(()));
}

#[test]
fn a_daemon_that_keeps_no_record_serves_a_line_as_it_did_but_never_a_named_phone() {
    let phone = Phone::connects(Claim::Unnamed(Allowed::follow()));
    let _lease = connected(&phone.listener, Capabilities::default());
    let _control = connected(&phone.listener, Capabilities::default());
    let api::ServerLine::Welcome(welcome) = phone.told() else {
        panic!("expected a welcome");
    };
    // It can't merge either, so there is nothing for the person to allow.
    assert_eq!(
        welcome.withheld,
        [
            api::Feature::StartWork,
            api::Feature::Publish,
            api::Feature::Pictures
        ]
    );
    assert_eq!(phone.hangs_up(), Ok(()));

    let phone = Phone::connects(named());
    let _lease = connected(&phone.listener, Capabilities::default());
    assert!(phone.hangs_up().unwrap_err().contains("older version"));
}

fn laptop(host_key: &str) -> api::IntroducedComputer {
    api::IntroducedComputer {
        name: "laptop".into(),
        user: "person".into(),
        port: 22,
        host_key: host_key.into(),
        hosts: vec!["laptop.example.ts.net".into()],
    }
}

#[test]
fn only_a_phone_its_line_names_is_told_of_other_computers() {
    for (claim, told) in [
        (named(), vec![laptop("one")]),
        (Claim::Unnamed(Allowed::asked()), Vec::new()),
    ] {
        let phone = Phone::connects_with(claim, || Some(vec![laptop("one")]));
        let mut lease = connected(&phone.listener, Capabilities::supported());
        answer(&mut lease, Ok(access::Reply::Connected(Allowed::asked())));
        let _control = connected(&phone.listener, Capabilities::supported());
        let api::ServerLine::Welcome(welcome) = phone.told() else {
            panic!("expected a welcome");
        };
        assert_eq!(welcome.computers, told);
        assert_eq!(phone.hangs_up(), Ok(()));
    }
}

#[test]
fn a_connected_phone_is_told_all_its_computers_whenever_they_change() {
    let mut reads = [
        Some(vec![laptop("one")]),
        None,
        // Read again, and the same.
        Some(vec![laptop("one")]),
        Some(vec![laptop("one"), laptop("two")]),
        Some(Vec::new()),
    ]
    .into_iter();
    let phone = Phone::connects_with(named(), move || reads.next().flatten());
    let mut lease = connected(&phone.listener, Capabilities::supported());
    answer(&mut lease, Ok(access::Reply::Connected(Allowed::asked())));
    let _control = connected(&phone.listener, Capabilities::supported());
    let api::ServerLine::Welcome(welcome) = phone.told() else {
        panic!("expected a welcome");
    };
    assert_eq!(welcome.computers, [laptop("one")]);
    for computers in [vec![laptop("one"), laptop("two")], Vec::new()] {
        assert_eq!(
            phone.told(),
            api::ServerLine::Event(api::Event::Computers { computers })
        );
    }
    assert_eq!(phone.hangs_up(), Ok(()));
}
