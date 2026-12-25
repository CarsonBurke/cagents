//! The real framed server and real PTYs, with an issued private caller scope.
//! Fault hooks surround the real request handler; they never fabricate replies.
use super::*;
use crate::{
    agent_execution::{Authority, Lineage},
    control::{ControlClient, ControlError},
    daemon::{HostLease, RuntimePaths},
    host::state::{HostLock, HostState},
    model::{
        HostIncarnation, HostSessionId, LaunchRecipe, TerminalContinuity, TerminalId,
        TerminalSession,
    },
    terminal::{TerminalEvent, TerminalHandle, TerminalSpawnOptions},
    terminal_ipc::TerminalCloseResult,
};
use cagents_terminal_client::HostedTerminalHandle;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const FIRST: &[u8] = b"FIRST_ONCE\n";
const SECOND: &[u8] = b"SECOND_AFTER_AUTH\n";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Operation {
    Authenticate,
    ListPage(Option<TerminalId>),
    Spawn(TerminalId),
    Attach(TerminalId),
    Visibility(TerminalId),
    OutputAck(TerminalId),
    Input(TerminalId, Vec<u8>),
    Other,
}

#[derive(Clone, Debug)]
struct Observed {
    client: ClientId,
    operation: Operation,
    refused: Option<ProtocolErrorCode>,
}

struct Hooks {
    observed: Mutex<Vec<Observed>>,
    lose_first_reply: AtomicBool,
    lost_reply: AtomicBool,
    paused_auth: AtomicBool,
    paused_source: AtomicBool,
    source_ready: crossbeam_channel::Sender<ClientId>,
    source_release: crossbeam_channel::Receiver<()>,
    gated: crossbeam_channel::Sender<ClientId>,
    release: crossbeam_channel::Receiver<()>,
}

thread_local! {
    static CONNECTION: RefCell<Option<(Arc<Hooks>, UnixStream)>> = const { RefCell::new(None) };
}

fn observed_request(
    host: &SharedHost,
    client: ClientId,
    request: ClientRequest,
) -> Result<RequestOutcome, ProtocolError> {
    let operation = match &request {
        ClientRequest::Authenticate { .. } => Operation::Authenticate,
        ClientRequest::ListPage { after } => Operation::ListPage(*after),
        ClientRequest::Spawn { session, .. } => Operation::Spawn(session.id),
        ClientRequest::Attach { terminal_id, .. } => Operation::Attach(*terminal_id),
        ClientRequest::SetVisibility { terminal_id, .. } => Operation::Visibility(*terminal_id),
        ClientRequest::TerminalAcknowledge { terminal_id, .. } => {
            Operation::OutputAck(*terminal_id)
        }
        ClientRequest::Input { terminal_id, bytes } => {
            Operation::Input(*terminal_id, bytes.clone())
        }
        _ => Operation::Other,
    };
    let hooks = CONNECTION.with(|value| value.borrow().as_ref().unwrap().0.clone());
    if operation == Operation::Authenticate
        && hooks.lost_reply.load(Ordering::Acquire)
        && !hooks.paused_auth.swap(true, Ordering::AcqRel)
    {
        hooks.gated.send(client).unwrap();
        hooks
            .release
            .recv_timeout(Duration::from_secs(5))
            .expect("release real reconnect authentication");
    }
    // All admission, registry, original-source, PTY and delivery behavior is real.
    let result = process_request(host, client, request);
    hooks.observed.lock().unwrap().push(Observed {
        client,
        operation: operation.clone(),
        refused: result.as_ref().err().map(|error| error.code),
    });
    if matches!(&operation, Operation::Attach(_))
        && result.is_ok()
        && hooks.lost_reply.load(Ordering::Acquire)
        && !hooks.paused_source.swap(true, Ordering::AcqRel)
    {
        // Subscription/real source selection already happened, but the actual
        // Attached response has not been queued. No replacement reply is made.
        hooks.source_ready.send(client).unwrap();
        hooks
            .source_release
            .recv_timeout(Duration::from_secs(5))
            .expect("release exact source descriptor");
    }
    if matches!(&operation, Operation::Input(_, bytes) if bytes == FIRST)
        && result.is_ok()
        && hooks.lose_first_reply.swap(false, Ordering::AcqRel)
    {
        // The real PTY input owner accepted this request; the later file witness
        // proves its effect. Lose only the reply on this exact accepted stream,
        // before serve_with can queue it.
        hooks.lost_reply.store(true, Ordering::Release);
        CONNECTION.with(|value| {
            value
                .borrow()
                .as_ref()
                .unwrap()
                .1
                .shutdown(Shutdown::Both)
                .unwrap()
        });
    }
    result
}

struct PrivateServer {
    host: SharedHost,
    socket: PathBuf,
    proof: HostSessionProof,
    hooks: Arc<Hooks>,
    gated: crossbeam_channel::Receiver<ClientId>,
    release: crossbeam_channel::Sender<()>,
    source_ready: crossbeam_channel::Receiver<ClientId>,
    source_release: crossbeam_channel::Sender<()>,
    stop: Arc<AtomicBool>,
    connections: Arc<Mutex<Vec<UnixStream>>>,
    accept: Option<thread::JoinHandle<Vec<thread::JoinHandle<()>>>>,
    _lease: HostLease,
}

impl PrivateServer {
    fn start(root: &Path, lose_first_reply: bool) -> (Self, ControlClient) {
        let paths = RuntimePaths::discover().unwrap();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(uuid::Uuid::new_v4().to_string()),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: HostIncarnation::new(uuid::Uuid::new_v4().to_string()),
        };
        let lease = HostLease::acquire(&paths, &proof).unwrap();
        let mut state = HostState::new(proof.clone());
        state.enable_holder_recovery();
        state.install_model(crate::host::model::Registry::at(&root.join("model.sqlite3")).unwrap());
        let host = Arc::new(HostLock::new(state));
        let listener = crate::descriptor::bind(&paths.socket).unwrap();
        fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (gate_tx, gated) = crossbeam_channel::bounded(1);
        let (release, release_rx) = crossbeam_channel::bounded(1);
        let (source_ready_tx, source_ready) = crossbeam_channel::bounded(1);
        let (source_release, source_release_rx) = crossbeam_channel::bounded(1);
        let hooks = Arc::new(Hooks {
            observed: Mutex::new(Vec::new()),
            lose_first_reply: AtomicBool::new(lose_first_reply),
            lost_reply: AtomicBool::new(false),
            paused_auth: AtomicBool::new(false),
            paused_source: AtomicBool::new(false),
            source_ready: source_ready_tx,
            source_release: source_release_rx,
            gated: gate_tx,
            release: release_rx,
        });
        let stop = Arc::new(AtomicBool::new(false));
        // Give only the bootstrap client fixture user admission. Every
        // connection on the named listener goes through kernel peer checks.
        let (bootstrap, bootstrap_server) = UnixStream::pair().unwrap();
        let connections = Arc::new(Mutex::new(vec![bootstrap_server.try_clone().unwrap()]));
        let accept = {
            let (host, hooks, stop, connections) = (
                host.clone(),
                hooks.clone(),
                stop.clone(),
                connections.clone(),
            );
            thread::spawn(move || {
                let bootstrap_host = host.clone();
                let mut clients = vec![thread::spawn(move || {
                    serve_fixture_user(bootstrap_server, 1, bootstrap_host);
                })];
                while !stop.load(Ordering::Acquire) {
                    match crate::descriptor::accept(&listener) {
                        Ok((stream, _)) => {
                            assert!(clients.len() < 12, "unexpected reconnect loop");
                            let client = clients.len() as ClientId + 1;
                            connections
                                .lock()
                                .unwrap()
                                .push(stream.try_clone().unwrap());
                            let (host, hooks) = (host.clone(), hooks.clone());
                            clients.push(thread::spawn(move || {
                                CONNECTION.with(|value| {
                                    *value.borrow_mut() = Some((hooks, stream.try_clone().unwrap()))
                                });
                                serve_with(stream, client, host, observed_request);
                                CONNECTION.with(|value| value.borrow_mut().take());
                            }));
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(error) => panic!("private accept failed: {error}"),
                    }
                }
                clients
            })
        };
        let server = Self {
            host,
            socket: paths.socket,
            proof,
            hooks,
            gated,
            release,
            source_ready,
            source_release,
            stop,
            connections,
            accept: Some(accept),
            _lease: lease,
        };
        let mut bootstrap = ControlClient::from_stream(bootstrap).unwrap();
        bootstrap.authenticate(Authority::default()).unwrap();
        (server, bootstrap)
    }

    fn issued_authority(&self, source: TerminalId) -> Authority {
        // This capability was actually issued by the real framed Spawn. Keep
        // it opaque; no token/string/env extraction, serialization or printing.
        crate::host::agent_execution::registry(&self.host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority(source)
            .unwrap()
    }

    fn worker(&self, id: TerminalId) -> TerminalHandle {
        self.host.lock().unwrap().terminals[&id].handle.clone()
    }

    fn operations(&self) -> Vec<Observed> {
        self.hooks.observed.lock().unwrap().clone()
    }

    fn settle(&mut self) -> bool {
        let mut settled = true;
        self.stop.store(true, Ordering::Release);
        let _ = self.release.try_send(());
        let _ = self.source_release.try_send(());
        // First close admission and join the accept owner, so no last accepted
        // stream can appear after the exact connection cleanup inventory.
        let deadline = Instant::now() + Duration::from_secs(5);
        let clients = if let Some(accept) = self.accept.take() {
            if before(deadline, || accept.is_finished()) {
                match accept.join() {
                    Ok(clients) => clients,
                    Err(_) => {
                        settled = false;
                        Vec::new()
                    }
                }
            } else {
                settled = false;
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for stream in self.connections.lock().unwrap().iter() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for client in clients {
            if before(deadline, || client.is_finished()) {
                settled &= client.join().is_ok();
            } else {
                settled = false;
            }
        }
        let workers = self
            .host
            .lock()
            .unwrap()
            .terminals
            .values()
            .map(|record| record.handle.clone())
            .collect::<Vec<_>>();
        for worker in workers {
            settled &= worker.close_checked(true) == TerminalCloseResult::Closed;
            settled &= worker.is_completed();
        }
        settled
    }

    fn finish(&mut self) {
        assert!(
            self.settle(),
            "original private server/PTY owners did not settle"
        );
    }
}

impl Drop for PrivateServer {
    fn drop(&mut self) {
        // The same exact owned streams/workers are used even during unwinding.
        let _ = self.settle();
    }
}

fn before(deadline: Instant, condition: impl Fn() -> bool) -> bool {
    while !condition() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

fn wait_until(description: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

fn terminal(root: &Path, name: &str) -> TerminalSession {
    let directory = root.join(name);
    fs::create_dir(&directory).unwrap();
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "printf ready > ready; while IFS= read -r line; do printf '%s\\n' \"$line\" >> input; printf 'SEEN:%s\\n' \"$line\"; done".into()],
        working_directory: directory,
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        transcript_path: None,
        resume_hint: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    }
}

fn full_caller(root: &Path) -> TerminalSession {
    let mut caller = terminal(root, "caller");
    let executable = caller.launch.working_directory.join("claude");
    fs::write(&executable, "#!/bin/sh\nexec cat\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    caller.launch.program = executable.to_str().unwrap().into();
    caller.launch.arguments = vec!["--permission-mode".into(), "bypassPermissions".into()];
    caller.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: caller.launch.clone(),
        last_exit: None,
    };
    caller
}

fn adapter(
    server: &PrivateServer,
    session: TerminalSession,
    authority: Authority,
) -> HostedTerminalHandle {
    HostedTerminalHandle::attach_or_spawn_at_with_authority(
        server.socket.clone(),
        session,
        TerminalSpawnOptions::default(),
        Some(server.proof.clone()),
        authority,
        |_| {},
    )
    .unwrap()
}

fn wait_error(handle: &HostedTerminalHandle) -> String {
    let events = handle.events();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("real refusal reaches adapter");
        if let TerminalEvent::Error { message, .. } = event {
            return message;
        }
        assert!(Instant::now() < deadline, "missing permanent refusal");
    }
}

#[test]
fn live_hosted_reset_has_an_exact_submitter_and_cannot_change_account_lifecycle() {
    use crate::{
        account::resets::ConsumeRequest, agent_execution::Lineage, device_service::Operation,
    };

    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (server, mut bootstrap) = PrivateServer::start(&root, true);
    let caller = terminal(&root, "reset-caller");
    bootstrap.spawn(caller.clone(), Default::default()).unwrap();

    let mut client = ControlClient::connect(&server.socket).unwrap();
    client
        .authenticate(server.issued_authority(caller.id))
        .unwrap();
    let host = &server.host;
    let id = *host
        .client_standing()
        .lock()
        .agent_clients
        .keys()
        .next()
        .unwrap();
    let actor = crate::host::agent_execution::terminals::reset_actor(host, id)
        .unwrap()
        .unwrap();
    assert_eq!(actor.lineage, Lineage(caller.id));
    assert_eq!(actor.session, Some(caller.id));

    // Use a nonexistent account so the admitted handler never contacts a provider.
    let account = format!("claude/{}", uuid::Uuid::new_v4()).parse().unwrap();
    let reset = client.device_operation(Operation::AccountReset {
        request: ConsumeRequest {
            account,
            reset_id: "fixture-grant".into(),
            idempotency_key: "fixture-key".into(),
            expected_identity: None,
        },
    });
    assert!(matches!(
        reset,
        Err(crate::control::ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::InvalidRequest,
            ..
        })
    ));
    let remove = client.device_operation(Operation::AccountLifecycle {
        operation: crate::account::remote::Operation::Remove {
            id: "claude/system".parse().unwrap(),
        },
    });
    assert!(matches!(
        remove,
        Err(crate::control::ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::PermissionDenied,
            ..
        })
    ));
}

#[test]
fn actual_server_reauthenticates_the_issued_caller_and_never_replays_accepted_pty_input() {
    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, true);
    let caller = full_caller(&root);
    bootstrap.spawn(caller.clone(), Default::default()).unwrap();
    let authority = server.issued_authority(caller.id);
    assert!(authority != Authority::default());
    let child = terminal(&root, "owned-child");
    let handle = adapter(&server, child.clone(), authority);
    handle.wait_until_attached(Duration::from_secs(5)).unwrap();
    wait_until("actual child shell", || {
        child.launch.working_directory.join("ready").exists()
    });
    let original = server.worker(child.id);
    handle.acknowledge_updates().unwrap();
    handle.input(FIRST).unwrap();
    let reconnect = server
        .gated
        .recv_timeout(Duration::from_secs(5))
        .expect("same adapter reconnects through real authentication");
    wait_until("first real PTY effect", || {
        fs::read(child.launch.working_directory.join("input"))
            .ok()
            .as_deref()
            == Some(FIRST)
    });
    handle.input(SECOND).unwrap();
    assert!(handle.wait_until_attached(Duration::ZERO).is_err());
    assert!(!server.host.client_standing().is_agent(reconnect));
    assert!(
        server
            .operations()
            .iter()
            .all(|event| event.client != reconnect)
    );
    assert_eq!(
        fs::read(child.launch.working_directory.join("input")).unwrap(),
        FIRST
    );
    server.release.send(()).unwrap();
    assert_eq!(
        server
            .source_ready
            .recv_timeout(Duration::from_secs(5))
            .unwrap(),
        reconnect
    );
    assert!(handle.wait_until_attached(Duration::ZERO).is_err());
    let stream = server.connections.lock().unwrap()[reconnect as usize - 1]
        .try_clone()
        .unwrap();
    let mut poll = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // A finite negative observation of this exact connection: no visibility,
    // output ACK, snapshot or queued input may precede the held descriptor.
    // SAFETY: poll borrows the live owned stream and one initialized pollfd.
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 100) }, 0);
    assert_eq!(
        server
            .operations()
            .iter()
            .filter(|event| event.client == reconnect)
            .map(|event| event.operation.clone())
            .collect::<Vec<_>>(),
        vec![
            Operation::Authenticate,
            Operation::ListPage(None),
            Operation::Attach(child.id)
        ]
    );
    server.source_release.send(()).unwrap();
    handle.wait_until_attached(Duration::from_secs(5)).unwrap();
    // Whether the first input arrived was never answered, so what was typed
    // before the reader could look is not sent after it.
    thread::sleep(Duration::from_millis(1_200));
    assert!(handle.take_typing_lost());
    assert_eq!(
        fs::read(child.launch.working_directory.join("input")).unwrap(),
        FIRST
    );
    handle.input(SECOND).unwrap();
    let expected = [FIRST, SECOND].concat();
    wait_until("input after real reauthentication", || {
        fs::read(child.launch.working_directory.join("input"))
            .ok()
            .as_deref()
            == Some(expected.as_slice())
    });
    assert!(server.worker(child.id).same_worker(&original));
    assert_eq!(
        server.host.client_standing().acting_for(reconnect),
        Some(Lineage(caller.id))
    );
    let operations = server.operations();
    let resumed = operations
        .iter()
        .filter(|event| event.client == reconnect)
        .map(|event| &event.operation)
        .collect::<Vec<_>>();
    assert_eq!(resumed[0], &Operation::Authenticate);
    assert_eq!(resumed[1], &Operation::ListPage(None));
    assert_eq!(resumed[2], &Operation::Attach(child.id));
    assert!(
        !resumed
            .iter()
            .any(|operation| matches!(operation, Operation::Spawn(_)))
    );
    assert_eq!(
        operations
            .iter()
            .filter(|event| event.operation == Operation::Input(child.id, FIRST.to_vec()))
            .count(),
        1
    );
    assert_eq!(
        operations
            .iter()
            .filter(|event| event.operation == Operation::Input(child.id, SECOND.to_vec()))
            .count(),
        1
    );
    wait_until("real rendered PTY output", || {
        handle.acknowledge_redraw(handle.generation());
        handle
            .snapshot()
            .lines
            .iter()
            .flat_map(|row| row.cells.iter())
            .map(|cell| cell.text.as_str())
            .collect::<String>()
            .contains("SEEN:SECOND_AFTER_AUTH")
    });
    // Retain the actual registered source and worker's original physical
    // evidence before public Shutdown. The raw offered recipe has no cleanup
    // authority, and no live-holder Inspect is supported or needed here.
    let original_source = {
        let state = server.host.lock().unwrap();
        let record = &state.terminals[&child.id];
        assert!(record.handle.same_worker(&original));
        assert_eq!(record.session.id, child.id);
        assert_eq!(record.session.launch, child.launch);
        assert_eq!(
            record.session.continuity.live_proof(),
            Some(server.proof.clone())
        );
        record.session.clone()
    };
    let original_holder = original.holder_identity().unwrap().clone();
    assert_eq!(original_holder.terminal, child.id);
    assert!(original_holder.root.is_current() && original_holder.holder.is_current());
    let root_pidfd = original.original_root_pidfd_for_test().unwrap();
    let mut root_event = libc::pollfd {
        fd: root_pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut root_event, 1, 0) }, 0);

    handle.shutdown().unwrap();
    wait_until("original child worker cleanup", || original.is_completed());
    wait_until("explicit original metadata retirement", || {
        !server
            .host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&child.id)
    });
    assert_eq!(unsafe { libc::poll(&mut root_event, 1, 0) }, 1);
    assert_ne!(root_event.revents & libc::POLLIN, 0);
    assert_eq!(root_event.revents & (libc::POLLERR | libc::POLLNVAL), 0);
    // Retention retires an explicitly closed original only after actual join,
    // its held holder pidfd exit and an authenticated exact-source receipt.
    assert!(matches!(
        original.completed_retirement(&original_source, &server.proof),
        crate::terminal::TerminalRetirement::Released
    ));
    assert!(matches!(
        original.completed_retirement(&child, &server.proof),
        crate::terminal::TerminalRetirement::Retained(_)
    ));
    wait_until("original root and holder reap", || {
        !original_holder.root.is_current() && !original_holder.holder.is_current()
    });
    assert!(
        !server
            .host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&child.id)
    );

    // Retired records also lose their subscription. The SAME attached adapter
    // must receive the precise real server refusal, never replay this input or
    // create a replacement actor. Absence alone does not establish cleanup.
    let closed_input = b"MUST_NOT_REACH_CLOSED_PTY\n";
    handle.input(closed_input.to_vec()).unwrap();
    let events = handle.events();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("retired PTY input refusal");
        if let TerminalEvent::Error { operation, message } = event
            && operation == "write terminal input"
        {
            assert!(message.contains("client is not attached to terminal"));
            break;
        }
        assert!(Instant::now() < deadline, "missing retired PTY refusal");
    }
    let operations = server.operations();
    for bytes in [FIRST, SECOND, closed_input.as_slice()] {
        assert_eq!(
            operations
                .iter()
                .filter(|event| event.operation == Operation::Input(child.id, bytes.to_vec()))
                .count(),
            1
        );
    }
    assert!(operations.iter().any(|event| {
        event.client == reconnect
            && event.operation == Operation::Input(child.id, closed_input.to_vec())
            && event.refused == Some(ProtocolErrorCode::PermissionDenied)
    }));
    assert_eq!(
        operations
            .iter()
            .filter(|event| matches!(&event.operation, Operation::Spawn(id) if *id == child.id))
            .count(),
        1,
        "only the original accepted spawn may exist"
    );
    assert_eq!(
        fs::read(child.launch.working_directory.join("input")).unwrap(),
        expected
    );
    assert!(
        !server
            .host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&child.id)
    );
    handle.stop_for_test();
    drop(handle);
    drop(bootstrap);
    server.finish();
}

#[test]
fn fixture_user_admission_is_confined_to_the_opted_in_connection() {
    let host = Arc::new(HostLock::new(HostState::new(HostSessionProof {
        host_session_id: "fixture-user-admission".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-incarnation".into(),
    })));
    let (fixture, fixture_server) = UnixStream::pair().unwrap();
    let (ordinary, ordinary_server) = UnixStream::pair().unwrap();
    let peer = crate::daemon::peer_credentials(&ordinary_server).unwrap();
    let requires_authority = crate::daemon::peer_requires_session_authority(&ordinary_server, peer);

    thread::scope(|scope| {
        scope.spawn(|| serve_fixture_user(fixture_server, 1, host.clone()));
        scope.spawn(|| serve(ordinary_server, 2, host.clone()));
        let mut fixture = ControlClient::from_stream(fixture).unwrap();
        let mut ordinary = ControlClient::from_stream(ordinary).unwrap();

        fixture.authenticate(Authority::default()).unwrap();
        let result = ordinary.authenticate(Authority::default());
        if requires_authority {
            assert!(matches!(
                result,
                Err(ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                })
            ));
        } else {
            result.unwrap();
        }
    });
}

#[test]
fn hosted_socket_peer_needs_session_authority_for_user_scoped_requests() {
    use crate::agent_execution::Operation;

    const SOCKET: &str = "CAGENTS_TEST_HOSTED_PEER_SOCKET";
    let name = thread::current().name().unwrap().to_owned();
    if let Some(socket) = std::env::var_os(SOCKET) {
        let mut client = ControlClient::connect(Path::new(&socket)).unwrap();
        client.list().unwrap();

        let denied = |error| {
            assert!(matches!(
                error,
                ControlError::Remote {
                    code: ProtocolErrorCode::PermissionDenied,
                    ..
                }
            ));
        };
        denied(client.authenticate(Authority::default()).unwrap_err());
        denied(
            client
                .agent(Authority::default(), Operation::List)
                .unwrap_err(),
        );

        let root = std::env::current_dir().unwrap();
        let mut inert = terminal(&root, "inert");
        inert.launch.program = "/bin/true".into();
        inert.launch.arguments.clear();
        inert.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: inert.launch.clone(),
            last_exit: None,
        };
        denied(client.spawn(inert, Default::default()).unwrap_err());
        fs::write(root.join("peer-checked"), b"ok").unwrap();
        return;
    }

    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, false);
    let mut caller = terminal(&root, "hosted-peer");
    caller.launch.program = std::env::current_exe().unwrap().to_str().unwrap().into();
    caller.launch.arguments = vec!["--exact".into(), name, "--nocapture".into()];
    caller
        .launch
        .environment
        .insert(SOCKET.into(), server.socket.to_str().unwrap().into());
    caller.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: caller.launch.clone(),
        last_exit: None,
    };
    bootstrap.spawn(caller.clone(), Default::default()).unwrap();
    let marker = caller.launch.working_directory.join("peer-checked");
    wait_until("hosted peer finishes its admission assertions", || {
        marker.exists()
    });
    assert_eq!(bootstrap.list().unwrap().len(), 1);
    assert!(
        bootstrap
            .agent(Authority::default(), Operation::List)
            .is_ok()
    );
    drop(bootstrap);
    server.finish();
}

/// An agent opens connections to the daemon as itself, and as if it were the
/// person by leaving out who it is. Neither may merge, or ask about it.
#[test]
fn no_connection_an_agent_opens_can_merge_a_pull_request() {
    use crate::{
        github::merging::{Asked, Confirmed, MergeMessage, MergeMethod, Request},
        github_identity::{GitHubRepoKey, PullRequestKey},
    };

    const SOCKET: &str = "CAGENTS_TEST_MERGING_AGENT_SOCKET";
    let key = PullRequestKey::new(
        GitHubRepoKey::new("merging.invalid", None, "o", "r").unwrap(),
        1,
    )
    .unwrap();
    let requests = [
        Request::Ask(Asked {
            pull_request: key.clone(),
            shown: None,
        }),
        Request::Merge(Box::new(Confirmed {
            pull_request: key,
            head: "a".repeat(40),
            base: "main".into(),
            method: MergeMethod::Squash,
            message: Some(MergeMessage {
                title: "Mine now".into(),
                body: String::new(),
            }),
            despite: Vec::new(),
        })),
    ];
    let refusal = |client: &mut ControlClient, request: &Request| match client
        .merge_pull_request(request.clone())
    {
        Err(ControlError::Remote { code, message, .. }) => (code, message),
        answer => panic!("{answer:?}"),
    };
    let name = thread::current().name().unwrap().to_owned();
    if let Some(socket) = std::env::var_os(SOCKET) {
        let mut unsaid = ControlClient::connect(Path::new(&socket)).unwrap();
        let mut itself = ControlClient::connect(Path::new(&socket)).unwrap();
        itself.authenticate(Authority::from_environment()).unwrap();
        for request in &requests {
            let (code, message) = refusal(&mut unsaid, request);
            assert_eq!(code, ProtocolErrorCode::PermissionDenied, "{message}");
            let (code, message) = refusal(&mut itself, request);
            assert_eq!(code, ProtocolErrorCode::PermissionDenied, "{message}");
            assert!(message.contains("Only the person merges"), "{message}");
        }
        fs::write("merging-checked", b"ok").unwrap();
        return;
    }

    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, false);
    let mut agent = terminal(&root, "merging-agent");
    agent.launch.program = std::env::current_exe().unwrap().to_str().unwrap().into();
    agent.launch.arguments = vec!["--exact".into(), name, "--nocapture".into()];
    agent
        .launch
        .environment
        .insert(SOCKET.into(), server.socket.to_str().unwrap().into());
    agent.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: agent.launch.clone(),
        last_exit: None,
    };
    bootstrap.spawn(agent.clone(), Default::default()).unwrap();
    let marker = agent.launch.working_directory.join("merging-checked");
    wait_until("the agent is refused on each connection", || {
        marker.exists()
    });
    // The person is let in, as far as the service this host doesn't run.
    for request in &requests {
        let (code, message) = refusal(&mut bootstrap, request);
        assert_eq!(code, ProtocolErrorCode::Internal, "{message}");
        assert!(message.contains("Work service"), "{message}");
    }
    drop(bootstrap);
    server.finish();
}

/// A window reads from another computer without first saying that the person
/// asks. An agent that leaves it out is refused as one that says it falsely,
/// and the person is answered the same either way.
#[test]
fn a_read_that_does_not_say_who_asks_is_admitted_as_one_that_says_the_person() {
    use crate::{
        device_service::{GitOperation, Operation as Device, editor},
        model::ProjectKind,
        repository::RepositoryRequest,
    };

    const SOCKET: &str = "CAGENTS_TEST_UNSAID_READER_SOCKET";
    let connect = |socket: &std::ffi::OsStr| ControlClient::connect(Path::new(socket)).unwrap();
    let denied = |error: ControlError, asked: &dyn std::fmt::Debug| {
        let refused = matches!(
            error,
            ControlError::Remote {
                code: ProtocolErrorCode::PermissionDenied,
                ..
            }
        );
        assert!(refused, "{asked:?}: {error:?}");
    };
    let name = thread::current().name().unwrap().to_owned();
    if let Some(socket) = std::env::var_os(SOCKET) {
        let root = std::env::current_dir().unwrap();
        fs::write(root.join("file"), "text").unwrap();
        let mut unsaid = connect(&socket);
        let mut said = connect(&socket);
        denied(said.authenticate(Authority::default()).unwrap_err(), &"who");
        let repository = |request| Device::Repository(serde_json::to_string(&request).unwrap());
        for read in [
            Device::List { path: root.clone() },
            Device::ListPage {
                path: root.clone(),
                after: None,
            },
            Device::Read {
                root: root.clone(),
                path: "file".into(),
            },
            Device::ReadImage {
                root: root.clone(),
                path: "file".into(),
            },
            Device::ProjectNavigation {
                repository: root.clone(),
                kind: ProjectKind::Git,
            },
            Device::Git {
                root: root.clone(),
                operation: GitOperation::Status,
            },
            repository(RepositoryRequest::Stashes {
                worktree: root.clone(),
            }),
        ] {
            for client in [&mut unsaid, &mut said] {
                denied(client.device_operation(read.clone()).unwrap_err(), &read);
            }
        }
        let file = editor::Request::Read {
            root: root.clone(),
            path: "file".into(),
        };
        for client in [&mut unsaid, &mut said] {
            let error = client.device_editor_operation(file.clone()).unwrap_err();
            denied(error, &file);
        }
        // What every session may look up, it may either way.
        let discover = Device::Discover { path: root.clone() };
        assert_eq!(
            unsaid.device_operation(discover.clone()).unwrap(),
            said.device_operation(discover).unwrap()
        );
        fs::write(root.join("reads-checked"), b"ok").unwrap();
        return;
    }

    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, false);
    let mut agent = terminal(&root, "reading-agent");
    agent.launch.program = std::env::current_exe().unwrap().to_str().unwrap().into();
    agent.launch.arguments = vec!["--exact".into(), name, "--nocapture".into()];
    agent
        .launch
        .environment
        .insert(SOCKET.into(), server.socket.to_str().unwrap().into());
    agent.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: agent.launch.clone(),
        last_exit: None,
    };
    let folder = agent.launch.working_directory.clone();
    bootstrap.spawn(agent, Default::default()).unwrap();
    wait_until("the agent's reads are refused both ways", || {
        folder.join("reads-checked").exists()
    });

    // The person's connection, before and after it says so.
    let file = editor::Request::Read {
        root: folder.clone(),
        path: "file".into(),
    };
    let mut answers = Vec::new();
    for says in [false, true] {
        if says {
            bootstrap.authenticate(Authority::default()).unwrap();
        }
        let listed = Device::List {
            path: folder.clone(),
        };
        let listed = bootstrap.device_operation(listed).unwrap();
        let read = bootstrap.device_editor_operation(file.clone()).unwrap();
        let Some(editor::Reply::Read(loaded)) = read else {
            panic!("the file was not read");
        };
        assert_eq!(loaded.text, "text");
        answers.push(listed);
    }
    assert_eq!(answers[0], answers[1]);
    drop(bootstrap);
    server.finish();
}

#[test]
fn actual_server_refuses_foreign_input_and_reused_or_changed_original_sources_before_effects() {
    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, false);
    let caller = terminal(&root, "caller");
    let sibling = terminal(&root, "sibling");
    bootstrap.spawn(caller.clone(), Default::default()).unwrap();
    bootstrap
        .spawn(sibling.clone(), Default::default())
        .unwrap();
    let authority = server.issued_authority(caller.id);
    let original = server.worker(sibling.id);
    wait_until("unrelated real shell", || {
        sibling.launch.working_directory.join("ready").exists()
    });

    // Observation/attachment remains public, but genuine lineage admission
    // refuses the first attempted mutation of an unrelated actual PTY.
    let foreign = adapter(&server, sibling.clone(), authority.clone());
    foreign.wait_until_attached(Duration::from_secs(5)).unwrap();
    foreign.input(b"MUST_NOT_REACH_SIBLING\n".to_vec()).unwrap();
    assert!(wait_error(&foreign).contains("belongs to another session"));
    foreign.wait_until_attached(Duration::ZERO).unwrap();
    foreign.stop_for_test();
    let foreign_client = server
        .operations()
        .iter()
        .find(|event| {
            event.operation == Operation::Input(sibling.id, b"MUST_NOT_REACH_SIBLING\n".to_vec())
        })
        .unwrap()
        .client;
    wait_until("refused client's actual disconnect", || {
        !server
            .host
            .lock()
            .unwrap()
            .clients
            .contains_key(&foreign_client)
    });
    assert!(!sibling.launch.working_directory.join("input").exists());
    assert!(server.worker(sibling.id).same_worker(&original));
    assert!(server.operations().iter().any(|event| event.operation
        == Operation::Input(sibling.id, b"MUST_NOT_REACH_SIBLING\n".to_vec())
        && event.refused == Some(ProtocolErrorCode::PermissionDenied)));
    drop(foreign);

    // Exact original-recipe mismatch is detected from the real inventory.
    // No Attach, restore vote, output ACK or queued input reaches the server.
    let before = server.operations().len();
    let mut changed = sibling.clone();
    changed
        .launch
        .arguments
        .push("different-original-recipe".into());
    let mismatch = adapter(&server, changed, authority.clone());
    mismatch
        .input(b"MUST_NOT_REACH_CHANGED_SOURCE\n".to_vec())
        .unwrap();
    assert!(wait_error(&mismatch).contains("different original source"));
    assert!(mismatch.wait_until_attached(Duration::ZERO).is_err());
    mismatch.stop_for_test();
    let after = server.operations();
    let new = &after[before..];
    assert_eq!(
        new.iter().map(|event| &event.operation).collect::<Vec<_>>(),
        vec![&Operation::Authenticate, &Operation::ListPage(None)]
    );
    assert!(!sibling.launch.working_directory.join("input").exists());
    drop(mismatch);

    // Actual fresh-only admission rejects taking over a predecessor before
    // spawning, recording a lineage or executing the fixture program.
    let mut reused = terminal(&root, "forbidden-relaunch");
    reused.predecessor = Some(caller.id);
    let refused = adapter(&server, reused.clone(), authority);
    refused.input(b"MUST_NOT_START\n".to_vec()).unwrap();
    assert!(wait_error(&refused).contains("may start a new terminal but not relaunch one"));
    assert!(refused.wait_until_attached(Duration::ZERO).is_err());
    refused.stop_for_test();
    assert!(!reused.launch.working_directory.join("ready").exists());
    assert!(
        !server
            .host
            .lock()
            .unwrap()
            .terminals
            .contains_key(&reused.id)
    );
    assert!(
        !crate::host::agent_execution::registry(&server.host)
            .unwrap()
            .lock()
            .unwrap()
            .lineage_recorded(reused.id)
            .unwrap()
    );
    assert!(
        server
            .operations()
            .iter()
            .any(|event| event.operation == Operation::Spawn(reused.id)
                && event.refused == Some(ProtocolErrorCode::PermissionDenied))
    );
    assert_eq!(bootstrap.list().unwrap().len(), 2);
    assert!(!server.worker(caller.id).is_completed());
    assert!(!original.is_completed());
    drop(refused);
    drop(bootstrap);
    server.finish();
}

#[test]
fn reserved_window_id_remains_unclaimable_after_losing_shell_authority() {
    let name = thread::current().name().unwrap().to_owned();
    let Some(root) = crate::host::exit_drain_tests::private_runtime_case(&name, None) else {
        return;
    };
    let (mut server, mut bootstrap) = PrivateServer::start(&root, false);
    let ids = bootstrap.reserve_terminal_ids().unwrap();
    let mut pane = terminal(&root, "proofless-pane");
    pane.id = ids[0];
    pane.launch.arguments.clear();
    pane.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: pane.launch.clone(),
        last_exit: None,
    };
    // The window can save its recipe independently of the daemon registry.
    let recipe = root.join("saved-pane.json");
    fs::write(&recipe, serde_json::to_vec(&pane).unwrap()).unwrap();
    let lost_commit = root.join("before-shell-authority.sqlite3");
    let registry_path = root.join("model.sqlite3");
    let db = rusqlite::Connection::open(&registry_path).unwrap();
    db.execute("VACUUM INTO ?1", [lost_commit.to_str().unwrap()])
        .unwrap();
    drop(db);

    bootstrap.spawn(pane.clone(), Default::default()).unwrap();
    assert!(server.issued_authority(pane.id) != Authority::default());
    drop(bootstrap);
    server.finish();
    drop(server);
    // Start from just the committed batch, without the original WAL.
    let reopened = root.join("reopened");
    fs::create_dir(&reopened).unwrap();
    fs::rename(lost_commit, reopened.join("model.sqlite3")).unwrap();
    let (mut server, mut bootstrap) = PrivateServer::start(&reopened, false);
    let saved: TerminalSession = serde_json::from_slice(&fs::read(recipe).unwrap()).unwrap();
    assert_eq!(saved, pane);
    assert!(saved.continuity.live_proof().is_none());
    assert!(
        crate::host::agent_execution::registry(&server.host)
            .unwrap()
            .lock()
            .unwrap()
            .retained_agent_authority_source(saved.id)
            .unwrap()
            .is_none()
    );

    let caller = full_caller(&root);
    bootstrap.spawn(caller.clone(), Default::default()).unwrap();
    let mut scoped = ControlClient::connect(&server.socket).unwrap();
    scoped
        .authenticate(server.issued_authority(caller.id))
        .unwrap();
    // An agent with Full approvals may reserve its own terminal IDs (#7705).
    // That grants nothing over the ID the window reserved, which follows.
    assert_eq!(
        scoped.reserve_terminal_ids().unwrap().len(),
        crate::terminal_ipc::TERMINAL_ID_BATCH_SIZE
    );
    assert!(matches!(
        scoped.spawn(saved.clone(), Default::default()),
        Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalAlreadyExists,
            ..
        })
    ));
    scoped
        .spawn(terminal(&root, "fresh-scoped"), Default::default())
        .unwrap();
    assert!(
        !bootstrap
            .list()
            .unwrap()
            .iter()
            .any(|entry| entry.session.id == saved.id)
    );
    assert!(
        bootstrap
            .reserve_terminal_ids()
            .unwrap()
            .iter()
            .all(|id| !ids.contains(id))
    );
    drop(scoped);
    drop(bootstrap);
    server.finish();
}
