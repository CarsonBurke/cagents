//! Owning App tasks over a private framed peer. Synthetic scope proves client
//! transport fidelity and refusal handling, not production Host authorization.
use super::*;
use crate::{
    agent_execution::Authority,
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::{Capabilities, Capability},
        named::{AutomationJson, AutomationWithVisibilityReply, Frame, NamedEnvelope},
        read_frame, write_frame,
    },
};
use cosmic::iced::futures::StreamExt;
use std::{
    ffi::OsString,
    fs::{self, File},
    io,
    os::unix::{
        ffi::OsStringExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::{Command, Stdio},
    thread::{self, JoinHandle},
};

const ROLE: &str = "CAGENTS_TEST_APPROVAL_AUTHORITY_ROLE";
const ROOT: &str = "CAGENTS_TEST_APPROVAL_PRIVATE_ROOT";
const TOKEN: &str = "synthetic-approval-original-scope";
const REFUSAL: &str = "Synthetic approval peer refused the captured scope";

fn proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new("approval-authority-fixture"),
        boot_id: BootId::new("fixture-boot"),
        host_incarnation: HostIncarnation::new("fixture-incarnation"),
    }
}

fn envelope(request: &ClientEnvelope, message: ServerMessage) -> ServerEnvelope {
    ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(request.request_id),
        proof: proof(),
        message,
    }
}

fn reply(peer: &mut UnixStream, request: &ClientEnvelope, message: ServerMessage) {
    write_frame(peer, &envelope(request, message)).unwrap();
}

fn respond(peer: &mut UnixStream, request: &ClientEnvelope, response: Response) {
    reply(
        peer,
        request,
        ServerMessage::Response {
            response: ServerResponse::Automation(response),
        },
    );
}

fn respond_command(
    peer: &mut UnixStream,
    request: &ClientEnvelope,
    response: crate::commands::Response,
) {
    reply(
        peer,
        request,
        ServerMessage::Response {
            response: ServerResponse::Command(response),
        },
    );
}

fn command_operation(request: &ClientEnvelope, authority: &Authority) -> crate::commands::Request {
    assert_eq!(request.proof.as_ref(), Some(&proof()));
    let ClientRequest::Command {
        authority: actual,
        operation,
    } = &request.request
    else {
        panic!("the App must send a command request");
    };
    assert_eq!(
        actual, authority,
        "command approval transport must retain inherited scope instead of User"
    );
    operation.clone()
}

fn answer_command_listing(peer: &mut UnixStream, authority: &Authority) {
    let commands: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(
        command_operation(&commands, authority),
        crate::commands::Request::Proposals {
            after: None,
            limit: crate::commands::MAX_PAGE as u32,
        }
    );
    if authority.token().is_some() {
        respond_command(
            peer,
            &commands,
            crate::commands::Response::Refused(crate::commands::RunError::PermissionDenied(
                REFUSAL.into(),
            )),
        );
    } else {
        respond_command(
            peer,
            &commands,
            crate::commands::Response::Proposals(Vec::new()),
        );
    }
}

fn operation(request: &ClientEnvelope, authority: &Authority) -> Request {
    assert_eq!(request.proof.as_ref(), Some(&proof()));
    let ClientRequest::Automation {
        authority: actual,
        operation,
    } = &request.request
    else {
        panic!("the App must send an automation request");
    };
    assert_eq!(
        actual, authority,
        "approval transport must retain inherited scope instead of User"
    );
    operation.clone()
}

/// Answers `expected`, which must come in the form that carries a whole
/// definition.
fn answer_json(
    peer: &mut UnixStream,
    authority: &Authority,
    expected: Request,
    response: Response,
) {
    let Some(Frame::Named(request)) = FrameCodec::new(MAX_FRAME_BYTES)
        .read_decoding(peer, Frame::<ClientEnvelope>::decode)
        .unwrap()
    else {
        panic!("the App must send the named automation request");
    };
    assert_eq!(request.proof, proof());
    assert_eq!(request.capability(), Some(Capability::AutomationJson));
    let AutomationJson {
        authority: actual,
        operation,
    } = request.decode_payload().unwrap();
    assert_eq!(
        &actual, authority,
        "approval transport must retain inherited scope instead of User"
    );
    assert_eq!(operation, expected);
    let reply = NamedEnvelope::new(
        PROTOCOL_VERSION,
        request.request_id,
        proof(),
        Capability::AutomationJson,
        AutomationWithVisibilityReply(response),
    )
    .unwrap();
    write_frame(peer, &reply.wire()).unwrap();
}

fn private_listener() -> UnixListener {
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    assert!(socket.starts_with(PathBuf::from(std::env::var_os(ROOT).unwrap())));
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    // Each effect finishes before the next fixture binds the same private
    // endpoint. No listener, production socket or detached worker survives.
    if socket.exists() {
        fs::remove_file(&socket).unwrap();
    }
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

fn accept_request(listener: &UnixListener) -> (UnixStream, ClientEnvelope) {
    let mut peer = accept(listener, None);
    // A connection that only handshakes would be a separate readiness
    // probe; readiness hands its connection to the request instead.
    let request = read_frame::<ClientEnvelope>(&mut peer)
        .unwrap()
        .expect("no separate readiness handshake or User fallback");
    (peer, request)
}

/// The App's next connection, welcomed by a daemon that has `offered`.
fn accept(listener: &UnixListener, offered: Option<Capability>) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut peer, _) = loop {
        match listener.accept() {
            Ok(accepted) => break accepted,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "App did not connect");
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => panic!("private listener: {error}"),
        }
    };
    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
    assert!(matches!(hello.request, ClientRequest::Connect { .. }));
    assert!(hello.proof.is_none());
    let welcome = envelope(
        &hello,
        ServerMessage::Response {
            response: ServerResponse::Connected {
                proof: proof(),
                resumed: Vec::new(),
            },
        },
    );
    match offered {
        Some(offered) => write_frame(&mut peer, &Capabilities::only(offered).with_frame(welcome)),
        None => write_frame(&mut peer, &welcome),
    }
    .unwrap();
    peer
}

struct Peer {
    worker: Option<JoinHandle<UnixListener>>,
}

impl Peer {
    fn new(
        proposal: crate::automations::Proposal,
        approved: Option<bool>,
        authority: Authority,
    ) -> Self {
        let listener = private_listener();
        let worker = thread::spawn(move || {
            let (mut peer, request) = accept_request(&listener);
            let expected = match approved {
                None => Request::PendingProposals {
                    repository: proposal.definition.agent.target.repository.clone(),
                    after: None,
                    limit: PER_PROJECT,
                },
                Some(approved) => Request::ResolveProposal {
                    id: proposal.id,
                    revision: proposal.revision,
                    approved,
                    // The form every version reads doesn't carry it.
                    shown_images: false,
                },
            };
            assert_eq!(operation(&request, &authority), expected);
            if authority.token().is_some() && approved.is_some() {
                reply(
                    &mut peer,
                    &request,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::PermissionDenied,
                        REFUSAL,
                        false,
                    )),
                );
            } else if let Some(approved) = approved {
                let mut receipt = proposal;
                receipt.state = if approved {
                    ProposalState::Approved {
                        target: uuid::Uuid::new_v4(),
                        revision: 1,
                    }
                } else {
                    ProposalState::Declined
                };
                respond(&mut peer, &request, Response::Proposal(Box::new(receipt)));
            } else {
                // Accept even scoped listing synthetically to exercise detail
                // transport authority. This does not simulate Host policy.
                respond(
                    &mut peer,
                    &request,
                    Response::Proposals(vec![(&proposal).into()]),
                );
                // Detail must use this same business connection and authority,
                // rather than recapturing scope or reconnecting as User.
                let detail: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
                assert_eq!(
                    operation(&detail, &authority),
                    Request::Proposal { id: proposal.id }
                );
                if authority.token().is_some() {
                    reply(
                        &mut peer,
                        &detail,
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::PermissionDenied,
                            REFUSAL,
                            false,
                        )),
                    );
                } else {
                    respond(&mut peer, &detail, Response::Proposal(Box::new(proposal)));
                }
                answer_command_listing(&mut peer, &authority);
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no request or User retry after the expected completion"
            );
            listener
        });
        Self {
            worker: Some(worker),
        }
    }

    /// A daemon with [`AutomationJson`]: one read of the owed requests finds
    /// `proposal`, whose approval, on a connection of its own, is answered
    /// with `receipt`. Scoped callers are answered too, as `new` does for a
    /// listing.
    fn json(
        proposal: crate::automations::Proposal,
        receipt: crate::automations::Proposal,
        authority: Authority,
    ) -> Self {
        let listener = private_listener();
        let worker = thread::spawn(move || {
            let offered = Some(Capability::AutomationJson);
            let mut reader = accept(&listener, offered);
            let listing: ClientEnvelope = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(
                operation(&listing, &authority),
                Request::PendingProposals {
                    repository: proposal.definition.agent.target.repository.clone(),
                    after: None,
                    limit: PER_PROJECT,
                }
            );
            respond(
                &mut reader,
                &listing,
                Response::Proposals(vec![(&proposal).into()]),
            );
            let (id, revision) = (proposal.id, proposal.revision);
            answer_json(
                &mut reader,
                &authority,
                Request::Proposal { id },
                Response::Proposal(Box::new(proposal)),
            );
            answer_command_listing(&mut reader, &authority);
            let mut decider = accept(&listener, offered);
            answer_json(
                &mut decider,
                &authority,
                Request::ResolveProposal {
                    id,
                    revision,
                    approved: true,
                    shown_images: true,
                },
                Response::Proposal(Box::new(receipt)),
            );
            for peer in [&mut decider, &mut reader] {
                assert!(
                    read_frame::<ClientEnvelope>(peer).unwrap().is_none(),
                    "the approval is sent once, and nothing after it"
                );
            }
            listener
        });
        Self {
            worker: Some(worker),
        }
    }

    /// Refusals retain the first connection; only an explicit peer closure
    /// causes the third read to establish a replacement under the same caller.
    fn cached_reads(
        proposal: crate::automations::Proposal,
        authority: Authority,
    ) -> (Self, std::sync::mpsc::Receiver<()>) {
        let listener = private_listener();
        let (closed, closure) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let read = |peer: &mut UnixStream, request: ClientEnvelope| {
                assert_eq!(
                    operation(&request, &authority),
                    Request::PendingProposals {
                        repository: proposal.definition.agent.target.repository.clone(),
                        after: None,
                        limit: PER_PROJECT,
                    },
                );
                respond(
                    peer,
                    &request,
                    Response::Proposals(vec![(&proposal).into()]),
                );
                let detail: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    operation(&detail, &authority),
                    Request::Proposal { id: proposal.id }
                );
                if authority.token().is_some() {
                    reply(
                        peer,
                        &detail,
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::PermissionDenied,
                            REFUSAL,
                            false,
                        )),
                    );
                } else {
                    respond(
                        peer,
                        &detail,
                        Response::Proposal(Box::new(proposal.clone())),
                    );
                }
                answer_command_listing(peer, &authority);
            };
            let (mut peer, first) = accept_request(&listener);
            read(&mut peer, first);
            // The next owed read must reach this stream, including after
            // the first detail read was refused. A reconnect cannot satisfy it.
            let second: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            read(&mut peer, second);
            drop(peer);
            closed.send(()).unwrap();
            let (mut replacement, third) = accept_request(&listener);
            read(&mut replacement, third);
            assert!(
                read_frame::<ClientEnvelope>(&mut replacement)
                    .unwrap()
                    .is_none(),
                "no request or User retry after the cached reads finish",
            );
            listener
        });
        (
            Self {
                worker: Some(worker),
            },
            closure,
        )
    }

    fn command_resolve(
        proposal: crate::commands::Proposal,
        approved: bool,
        authority: Authority,
    ) -> Self {
        let listener = private_listener();
        let worker = thread::spawn(move || {
            let (mut peer, request) = accept_request(&listener);
            assert_eq!(
                command_operation(&request, &authority),
                crate::commands::Request::ResolveProposal {
                    id: proposal.id,
                    revision: proposal.revision,
                    approved,
                }
            );
            if authority.token().is_some() {
                respond_command(
                    &mut peer,
                    &request,
                    crate::commands::Response::Refused(
                        crate::commands::RunError::PermissionDenied(REFUSAL.into()),
                    ),
                );
            } else {
                let mut receipt = proposal;
                receipt.state = if approved {
                    ProposalState::Approved {
                        target: uuid::Uuid::new_v4(),
                        revision: 1,
                    }
                } else {
                    ProposalState::Declined
                };
                respond_command(
                    &mut peer,
                    &request,
                    crate::commands::Response::Proposal(Box::new(receipt)),
                );
            }
            assert!(
                read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
                "no request or User retry after command decision completion"
            );
            listener
        });
        Self {
            worker: Some(worker),
        }
    }

    fn finished(mut self) {
        let listener = self.worker.take().unwrap().join().unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "the App must not open a fallback connection"
        );
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn complete(runtime: &tokio::runtime::Runtime, task: Task<Message>) -> Action {
    runtime.block_on(async {
        let mut stream = iced::runtime::task::into_stream(task).expect("App task must run");
        tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    Message::AutomationApproval(action),
                )) = action
                {
                    return action;
                }
            }
            panic!("approval task did not produce its owning completion");
        })
        .await
        .expect("private approval task exceeded its bound")
    })
}

fn exercise_app() {
    let private =
        PathBuf::from(std::env::var_os(ROOT).expect("only isolated children run App tasks"));
    assert_eq!(
        std::env::var_os("XDG_RUNTIME_DIR"),
        Some(private.join("runtime").into_os_string())
    );
    let authority = Authority::from_environment();
    let scoped = authority.token().is_some();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for approved in [None, Some(false), Some(true)] {
        let (mut app, proposal) = reviewing();
        let peer = Peer::new(proposal.clone(), approved, authority.clone());
        let task = effect(&mut app, &proposal, approved);
        let completion = complete(&runtime, task);
        match &completion {
            Action::Read { result, .. } => {
                assert_eq!(approved, None);
                if scoped {
                    assert_eq!(
                        result.as_ref().as_ref().unwrap_err(),
                        "This window's agent session isn't allowed to view requests for new bots."
                    );
                } else {
                    assert_eq!(
                        result.as_ref().as_ref().unwrap().proposals,
                        vec![Proposal::from(proposal.clone())]
                    );
                }
            }
            Action::Finished { result, .. } => {
                assert!(approved.is_some());
                if scoped {
                    assert_eq!(
                        result.as_ref().as_ref().unwrap_err(),
                        "This window's agent session isn't allowed to approve or decline requests for new bots."
                    );
                } else {
                    assert_ne!(
                        result.as_ref().as_ref().unwrap().state(),
                        ProposalState::Pending
                    );
                }
            }
            _ => panic!("unexpected App completion"),
        }
        drop(app.update_automation_approval(completion));
        assert!(!app.automation_approval.reading);
        assert!(!app.automation_approval.deciding);
        if approved.is_none() {
            assert!(!app.automation_approval_open());
            assert_eq!(
                app.automation_approval.available,
                if scoped {
                    Vec::new()
                } else {
                    vec![Proposal::from(proposal)]
                }
            );
        } else if scoped {
            assert_eq!(
                app.automation_approval.proposal,
                Some(Proposal::from(proposal.clone()))
            );
            assert_eq!(
                app.automation_approval.available,
                vec![Proposal::from(proposal)]
            );
            assert_eq!(
                app.automation_approval.error.as_deref(),
                Some(
                    "This window's agent session isn't allowed to approve or decline requests for new bots."
                )
            );
        } else {
            assert!(!app.automation_approval_open());
            assert!(app.automation_approval.available.is_empty());
        }
        drop(app); // Release the retained approval reader before checking EOF.
        peer.finished();
    }
    // Verify saved-command proposal resolution also preserves inherited authority.
    for approved in [false, true] {
        let mut app = super::super::super::tests::context_inspector_test_app(false);
        app.refresh_ui.focused = true;
        let cmd = command_proposal(crate::agent_execution::Lineage(
            crate::model::TerminalId::new(),
        ));
        app.automation_approval.available = vec![Proposal::from(cmd.clone())];
        drop(app.update(Message::AutomationApproval(Action::Open {
            id: cmd.id,
            revision: cmd.revision,
        })));
        assert!(app.automation_approval_open());
        let peer = Peer::command_resolve(cmd.clone(), approved, authority.clone());
        let task = app.update_automation_approval(Action::Decide {
            id: cmd.id,
            revision: cmd.revision,
            generation: app.automation_approval.generation,
            approved,
        });
        let completion = complete(&runtime, task);
        match &completion {
            Action::Finished { result, .. } => {
                if scoped {
                    assert!(result.as_ref().is_err());
                } else {
                    assert_ne!(
                        result.as_ref().as_ref().unwrap().state(),
                        ProposalState::Pending
                    );
                }
            }
            _ => panic!("unexpected command resolve completion"),
        }
        drop(app.update_automation_approval(completion));
        if scoped {
            assert_eq!(
                app.automation_approval.proposal,
                Some(Proposal::from(cmd.clone()))
            );
        } else {
            assert!(!app.automation_approval_open());
            assert!(app.automation_approval.available.is_empty());
        }
        drop(app);
        peer.finished();
    }
    // Derive the oracle from the synthetic role, independently of the
    // production environment parser: only an ordinary User's effects prove
    // the daemon ready, starting it when it is gone.
    let readiness = !scoped && std::env::var(ROLE).as_deref() != Ok("user-no-start");
    for approved in [None, Some(false), Some(true)] {
        let error = absent_daemon_error(&runtime, approved, None);
        assert_eq!(
            error.contains(&request_failure::update_refusal()),
            readiness,
            "{approved:?}: scoped or no-start effects must not run readiness or autostart: {error}"
        );
    }
}

/// The App task that reads owed requests, or decides `proposal` when
/// `approved` is given.
fn effect(
    app: &mut Cagents,
    proposal: &crate::automations::Proposal,
    approved: Option<bool>,
) -> Task<Message> {
    if let Some(approved) = approved {
        app.update_automation_approval(Action::Decide {
            id: proposal.id,
            revision: proposal.revision,
            generation: app.automation_approval.generation,
            approved,
        })
    } else {
        drop(app.cancel_automation_approval());
        app.automation_approval.available.clear();
        assert!(app.automation_approval_read_owed());
        app.read_owed_automation_requests()
    }
}

/// What the `approved` effect reports with the daemon gone from its stale
/// socket while the update launch fence is held. Starts no daemon. A read
/// given the `kept` connection finds it closed and reconnects.
fn absent_daemon_error(
    runtime: &tokio::runtime::Runtime,
    approved: Option<bool>,
    kept: Option<transport::Connection>,
) -> String {
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    assert!(UnixStream::connect(&socket).is_err(), "the daemon is gone");
    let _fence = request_failure::hold_launch_fence();
    let (mut app, proposal) = reviewing();
    let task = effect(&mut app, &proposal, approved);
    // Seeded after `effect`, which may cancel and so drop a kept reader.
    let reconnects = kept.is_some();
    *app.automation_approval.reader.lock().unwrap() = kept;
    let error = match complete(runtime, task) {
        Action::Read { result, .. } => result.as_ref().as_ref().unwrap_err().clone(),
        Action::Finished { result, .. } => result.as_ref().as_ref().unwrap_err().clone(),
        _ => panic!("unexpected App completion"),
    };
    assert!(
        UnixStream::connect(&socket).is_err(),
        "no background service was started"
    );
    if reconnects {
        assert!(
            app.automation_approval.reader.lock().unwrap().is_none(),
            "the closed connection was given up for a new one"
        );
    }
    error
}

/// A connection, made by `authority`, whose daemon has since closed it.
fn closed_connection(authority: Authority) -> transport::Connection {
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    let server = thread::spawn(move || {
        let hello: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        reply(
            &mut server_stream,
            &hello,
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof(),
                    resumed: Vec::new(),
                },
            },
        );
        server_stream.shutdown(std::net::Shutdown::Both).unwrap();
    });
    let client = crate::control::ControlClient::from_stream(client_stream).unwrap();
    server.join().unwrap();
    transport::Connection::from_client(client, authority)
}

/// Drive event-owed App reads across refusal, reuse, and daemon disconnect.
/// The role defines the oracle independently of the production env parser.
fn exercise_cache(role: &str) {
    let authority = match role {
        "user" | "user-no-start" => Authority::default(),
        "present" => Authority::session(TOKEN.into()),
        "empty" | "non-unicode" => Authority::session(String::new()),
        _ => unreachable!(),
    };
    let scoped = authority.token().is_some();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut app, proposal) = reviewing();
    drop(app.cancel_automation_approval());
    app.automation_approval.available.clear();
    let (peer, closure) = Peer::cached_reads(proposal.clone(), authority.clone());
    for read in 0..3 {
        if read == 2 {
            // The second reply can reach the App before the server closes.
            // Wait for closure so the third read deterministically reconnects.
            closure.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let task = if read == 0 {
            assert!(app.automation_approval_read_owed());
            app.read_owed_automation_requests()
        } else {
            // A new daemon event owes a read even after a successful read,
            // and clears a previous refusal's retry backoff. The event does
            // not replace the retained connection or its captured caller.
            app.automation_requests_changed(Some(&proposal.definition.agent.target.repository))
        };
        let completion = complete(&runtime, task);
        let Action::Read { result, .. } = &completion else {
            panic!("a pending approval read must produce its owning completion");
        };
        if scoped {
            assert_eq!(
                result.as_ref().as_ref().unwrap_err(),
                "This window's agent session isn't allowed to view requests for new bots."
            );
        } else {
            assert_eq!(
                result.as_ref().as_ref().unwrap().proposals,
                vec![Proposal::from(proposal.clone())]
            );
        }
        drop(app.update_automation_approval(completion));
        assert!(!app.automation_approval.reading);
        assert!(!app.automation_approval_open());
        assert_eq!(
            app.automation_approval.available,
            if scoped {
                Vec::new()
            } else {
                vec![Proposal::from(proposal.clone())]
            }
        );
        assert!(
            app.automation_approval.reader.lock().unwrap().is_some(),
            "an answered read retains its connection, including scope refusals",
        );
        assert_eq!(
            app.automation_approval_read_owed(),
            scoped,
            "successful reads settle the event; refused reads stay owed",
        );
    }
    drop(app);
    peer.finished();
    // A read whose kept connection closed reconnects under the same policy.
    let error = absent_daemon_error(&runtime, None, Some(closed_connection(authority)));
    assert_eq!(
        error.contains(&request_failure::update_refusal()),
        role == "user",
        "a reconnecting read keeps the caller's startup policy: {error}"
    );
}

/// Reads, opens and approves a request with the settings that only
/// [`AutomationJson`] carries together. The receipt must have them as well.
fn exercise_json() {
    let authority = Authority::from_environment();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for loses_reuse_time in [false, true] {
        let (mut app, mut proposal) = reviewing();
        for definition in [&mut proposal.requested, &mut proposal.definition] {
            definition.session_mode = SessionMode::Reuse;
            definition.reuse_minutes = Some(45);
            definition.visibility = Some(crate::automations::Visibility::Headless);
            definition.validate().unwrap();
        }
        let mut receipt = proposal.clone();
        receipt.state = ProposalState::Approved {
            target: uuid::Uuid::new_v4(),
            revision: 1,
        };
        if loses_reuse_time {
            receipt.requested.reuse_minutes = None;
            receipt.definition.reuse_minutes = None;
        }
        let peer = Peer::json(proposal.clone(), receipt, authority.clone());

        let read = effect(&mut app, &proposal, None);
        let read = complete(&runtime, read);
        drop(app.update_automation_approval(read));
        let reviewed = Proposal::from(proposal.clone());
        assert_eq!(
            app.automation_approval.available,
            std::slice::from_ref(&reviewed)
        );
        drop(app.update(Message::AutomationApproval(Action::Open {
            id: proposal.id,
            revision: proposal.revision,
        })));
        assert_eq!(app.automation_approval.proposal.as_ref(), Some(&reviewed));

        let decision = effect(&mut app, &proposal, Some(true));
        let decision = complete(&runtime, decision);
        drop(app.update_automation_approval(decision));
        assert!(!app.automation_approval.deciding);
        if loses_reuse_time {
            assert_eq!(app.automation_approval.proposal.as_ref(), Some(&reviewed));
            assert_eq!(
                app.automation_approval.error.as_deref(),
                Some("The background service did not return the exact resolved approval receipt")
            );
        } else {
            assert_eq!(app.automation_approval.error, None);
            assert!(!app.automation_approval_open());
            assert!(app.automation_approval.available.is_empty());
        }
        drop(app); // Release the retained approval reader before checking EOF.
        peer.finished();
    }
}

#[test]
fn owning_app_approval_tasks_preserve_inherited_authority_and_user_flow() {
    if let Some(role) = std::env::var_os(ROLE) {
        assert!(
            ["user", "user-no-start", "present", "empty", "non-unicode"]
                .contains(&role.to_str().unwrap())
        );
        exercise_app();
        exercise_json();
        exercise_cache(role.to_str().unwrap());
        return;
    }
    let selector = thread::current().name().unwrap().to_owned();
    for role in ["present", "empty", "non-unicode", "user", "user-no-start"] {
        let private = tempfile::Builder::new()
            .prefix("approval-")
            .tempdir_in("/var/tmp")
            .unwrap();
        for leaf in ["home", "runtime", "config", "data", "cache", "state"] {
            let path = private.path().join(leaf);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let stdout = private.path().join("stdout");
        let stderr = private.path().join("stderr");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .args(["--exact", &selector, "--nocapture", "--test-threads=1"])
            .current_dir(private.path())
            .env(ROLE, role)
            .env(ROOT, private.path())
            .env("PATH", "/nonexistent-approval-fixture-bin")
            .env("HOME", private.path().join("home"))
            .env("XDG_RUNTIME_DIR", private.path().join("runtime"))
            .env("XDG_CONFIG_HOME", private.path().join("config"))
            .env("XDG_DATA_HOME", private.path().join("data"))
            .env("XDG_CACHE_HOME", private.path().join("cache"))
            .env("XDG_STATE_HOME", private.path().join("state"))
            .stdin(Stdio::null())
            .stdout(File::create(&stdout).unwrap())
            .stderr(File::create(&stderr).unwrap());
        if role == "user-no-start" {
            command.env("CAGENTS_NO_START", "YeS");
        }
        if !matches!(role, "user" | "user-no-start") {
            command.env(
                crate::agent_execution::AUTHORITY_ENV,
                match role {
                    "present" => OsString::from(TOKEN),
                    "empty" => OsString::new(),
                    "non-unicode" => OsString::from_vec(vec![0xff]),
                    _ => unreachable!(),
                },
            );
        }
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("private approval child exceeded its bound: {role}");
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert!(fs::metadata(&stdout).unwrap().len() <= 1024 * 1024);
        assert!(fs::metadata(&stderr).unwrap().len() <= 1024 * 1024);
        let stdout = fs::read_to_string(stdout).unwrap();
        let stderr = fs::read_to_string(stderr).unwrap();
        assert!(!stdout.contains(TOKEN) && !stderr.contains(TOKEN));
        assert!(status.success(), "{role}: {stdout}\n{stderr}");
        assert!(stdout.contains("1 passed; 0 failed; 0 ignored;"));
    }
}
