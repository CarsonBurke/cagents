use super::*;
use crate::{
    chat::{Launch, Session},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION,
        ProtocolError, ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
        capabilities::Capabilities,
        named::{Frame, NamedEnvelope, Operation as _, ResolveExistingChat},
        read_frame, write_frame,
    },
};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixListener},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

/// The real startup Tasks call the public chat client. Keep their daemon and
/// every application path in a separate process, away from the user's services
/// and tests running concurrently in this binary.
fn isolated(name: &str) -> bool {
    const CHILD: &str = "CAGENTS_STARTUP_ADMISSION_TEST";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return false;
    }
    let root = tempfile::tempdir().unwrap();
    for leaf in ["home", "data", "config", "state", "cache", "run", "tmp"] {
        std::fs::create_dir(root.path().join(leaf)).unwrap();
        std::fs::set_permissions(
            root.path().join(leaf),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("app::shared_views::tests::startup_admission::{name}"),
            "--nocapture",
        ])
        .env_clear()
        .env(CHILD, name)
        .env("HOME", root.path().join("home"))
        .env("XDG_DATA_HOME", root.path().join("data"))
        .env("XDG_CONFIG_HOME", root.path().join("config"))
        .env("XDG_STATE_HOME", root.path().join("state"))
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("XDG_RUNTIME_DIR", root.path().join("run"))
        .env("TMPDIR", root.path().join("tmp"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated startup failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    true
}

#[derive(Clone)]
struct UpgradeScript {
    source: Session,
    canonical: Session,
    refuse_lineage: bool,
    /// Other panes' exact sessions this daemon also attaches.
    attachable: Vec<Session>,
}

fn scripted_proof() -> HostSessionProof {
    HostSessionProof {
        host_session_id: "live-host".into(),
        boot_id: "boot".into(),
        host_incarnation: "live-incarnation".into(),
    }
}

fn current_owner(pane: &mut Pane) -> Session {
    let CardKind::Chat(session) = &mut pane.kind else {
        unreachable!()
    };
    session.proof = Some(scripted_proof());
    session.clone()
}

struct ScriptedDaemon {
    providers: Arc<Mutex<Vec<Session>>>,
    resolutions: Arc<Mutex<Vec<Session>>>,
    commands: Arc<Mutex<Vec<(TerminalId, crate::chat::Command)>>>,
    connections: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>>,
    stopped: Arc<AtomicBool>,
    refuse_attachment: Arc<AtomicBool>,
    visibility_cancellations: Arc<AtomicUsize>,
    visibility_canceled: std::sync::mpsc::Receiver<u64>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ScriptedDaemon {
    fn start() -> Self {
        Self::with_upgrade(None)
    }

    fn with_upgrade(upgrade: Option<UpgradeScript>) -> Self {
        Self::with_attachment(upgrade, false)
    }

    fn with_owner(session: Session) -> Self {
        assert_eq!(session.proof, Some(scripted_proof()));
        // Ordinary startup attaches this exact current owner. The dedicated
        // upgrade fixtures below retain old-proof lineage and writer coverage.
        Self::with_upgrade(Some(UpgradeScript {
            source: session.clone(),
            canonical: session,
            refuse_lineage: false,
            attachable: Vec::new(),
        }))
    }

    fn with_attachment(upgrade: Option<UpgradeScript>, refuse_attachment: bool) -> Self {
        Self::with_workspace(upgrade, refuse_attachment, false)
    }

    fn with_workspace(
        upgrade: Option<UpgradeScript>,
        refuse_attachment: bool,
        reopening: bool,
    ) -> Self {
        let socket = crate::terminal_ipc::daemon_socket_path().unwrap();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let providers = Arc::new(Mutex::new(Vec::new()));
        let resolutions = Arc::new(Mutex::new(Vec::new()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let refuse_attachment = Arc::new(AtomicBool::new(refuse_attachment));
        let visibility_cancellations = Arc::new(AtomicUsize::new(0));
        let (visibility_canceled_tx, visibility_canceled) = std::sync::mpsc::channel();
        let cancellations = visibility_cancellations.clone();
        let recorded = providers.clone();
        let resolved = resolutions.clone();
        let sent = commands.clone();
        let sockets = connections.clone();
        let stop = stopped.clone();
        let refuse = refuse_attachment.clone();
        let worker = std::thread::spawn(move || {
            let proof = scripted_proof();
            let mut clients = Vec::new();
            while !stop.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(error) => panic!("scripted daemon accept: {error}"),
                };
                // Darwin accepts connections with the listener's nonblocking flag.
                stream.set_nonblocking(false).unwrap();
                // Register cancellation under the same lock used by Drop.
                // A successful attachment stays alive until the test ends.
                let mut held = sockets.lock().unwrap();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                held.push(stream.try_clone().unwrap());
                drop(held);
                let recorded = recorded.clone();
                let resolved = resolved.clone();
                let sent = sent.clone();
                let proof = proof.clone();
                let upgrade = upgrade.clone();
                let stop = stop.clone();
                let refuse = refuse.clone();
                let cancellations = cancellations.clone();
                let visibility_canceled_tx = visibility_canceled_tx.clone();
                clients.push(std::thread::spawn(move || {
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
                    loop {
                        let (request, named_resolution) = match codec.read_decoding(&mut stream, Frame::<ClientEnvelope>::decode) {
                            Ok(Some(Frame::Baseline(request))) => (request, false),
                            Ok(Some(Frame::Named(request))) => {
                                assert_eq!(request.capability(), Some(ResolveExistingChat::CAPABILITY));
                                let ResolveExistingChat { source } = request.decode_payload().unwrap();
                                (ClientEnvelope {
                                    version: request.version,
                                    request_id: request.request_id,
                                    proof: Some(request.proof),
                                    request: ClientRequest::ResolveUpgradeChat { source },
                                }, true)
                            }
                            Ok(None) => break,
                            Err(_) if stop.load(Ordering::Acquire) => break,
                            // A client that closes with a reply it never read
                            // still queued resets the connection rather than
                            // ending it; either way it has hung up.
                            Err(crate::terminal_ipc::FrameError::Io(error))
                                if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                            Err(error) => panic!("scripted client read: {error}"),
                        };
                        // Any chat this script attaches has its own visibility
                        // worker, and closing its handle drops that connection.
                        let replaceable_visibility = matches!(
                            &request.request,
                            ClientRequest::ChatVisibility { chat_id, .. }
                                if upgrade.as_ref().is_some_and(|script| {
                                    *chat_id == script.canonical.id
                                        || script.attachable.iter().any(|session| session.id == *chat_id)
                                })
                        );
                        let requested = format!("{:?}", request.request);
                        let message = match request.request {
                            ClientRequest::Connect { .. } => ServerMessage::Response {
                                response: ServerResponse::Connected {
                                    proof: proof.clone(),
                                    resumed: Vec::new(),
                                },
                            },
                            ClientRequest::StartupState => ServerMessage::Response {
                                response: ServerResponse::StartupState(
                                    crate::terminal_ipc::StartupState::Ready,
                                ),
                            },
                            ClientRequest::ReadWorkspaceMetadata {
                                query: crate::workspace_model::metadata::Query::Identity,
                            } if reopening => ServerMessage::Error(ProtocolError::new(
                                ProtocolErrorCode::StoreBusy,
                                "The replacement is reopening the shared workspace and its writers",
                                true,
                            )),
                            ClientRequest::ResolveUpgradeChat { source } => {
                                assert!(!reopening || named_resolution, "reopening must only look for an existing owner");
                                resolved.lock().unwrap().push(source.clone());
                                if let Some(script) = &upgrade {
                                    assert_eq!(source, script.source);
                                    if !script.refuse_lineage {
                                        ServerMessage::Response {
                                            response: ServerResponse::UpgradeChatResolved {
                                                session: script.canonical.clone(),
                                            },
                                        }
                                    } else {
                                        ServerMessage::Error(ProtocolError::new(
                                            ProtocolErrorCode::TerminalUnavailable,
                                            "No upgrade lineage in this fixture",
                                            false,
                                        ))
                                    }
                                } else {
                                    ServerMessage::Error(ProtocolError::new(
                                        ProtocolErrorCode::TerminalUnavailable,
                                        "No upgrade lineage in this fixture",
                                        false,
                                    ))
                                }
                            }
                            ClientRequest::ChatStart { session, .. } => {
                                assert!(
                                    upgrade.is_none(),
                                    "automatic restore cannot start a provider"
                                );
                                recorded.lock().unwrap().push(session);
                                ServerMessage::Error(ProtocolError::new(
                                    ProtocolErrorCode::TerminalUnavailable,
                                    "Scripted provider admission recorded",
                                    false,
                                ))
                            }
                            ClientRequest::ChatAttach { session } => {
                                recorded.lock().unwrap().push(session.clone());
                                if let Some(script) = &upgrade {
                                    assert!(
                                        session == script.canonical
                                            || script.attachable.contains(&session),
                                        "unexpected attachment: {session:?}"
                                    );
                                    if refuse.load(Ordering::Acquire) {
                                        ServerMessage::Error(ProtocolError::new(
                                            ProtocolErrorCode::TerminalUnavailable,
                                            "Scripted exact attachment refused",
                                            false,
                                        ))
                                    } else {
                                        let response = ServerResponse::ChatAttached {
                                            snapshot: crate::chat::Snapshot {
                                                session_id: session.launch.session_id.clone(),
                                                ready: true,
                                                ..Default::default()
                                            },
                                            session,
                                        };
                                        ServerMessage::Response { response }
                                    }
                                } else {
                                    ServerMessage::Error(ProtocolError::new(
                                        ProtocolErrorCode::TerminalUnavailable,
                                        "Scripted provider admission recorded",
                                        false,
                                    ))
                                }
                            }
                            ClientRequest::ChatRead { chat_id, .. } if upgrade.is_some() => {
                                ServerMessage::Response {
                                    response: ServerResponse::ChatSnapshot {
                                        chat_id,
                                        snapshot: None,
                                    },
                                }
                            }
                            ClientRequest::ChatVisibility { .. }
                            | ClientRequest::ChatAcknowledge { .. }
                            | ClientRequest::ChatDetach { .. }
                                if upgrade.is_some() =>
                            {
                                ServerMessage::Response {
                                    response: ServerResponse::Accepted,
                                }
                            }
                            ClientRequest::ChatCommand { chat_id, command }
                            | ClientRequest::ChatDeliver { chat_id, command, .. }
                                if reopening =>
                            {
                                assert_eq!(chat_id, upgrade.as_ref().unwrap().canonical.id);
                                sent.lock().unwrap().push((chat_id, command));
                                ServerMessage::Response { response: ServerResponse::Accepted }
                            }
                            other => panic!("unexpected startup request: {other:?}"),
                        };
                        let reply = ServerEnvelope {
                            version: PROTOCOL_VERSION,
                            request_id: Some(request.request_id),
                            proof: proof.clone(),
                            message,
                        };
                        let capability = ResolveExistingChat::CAPABILITY;
                        let result = match &reply.message {
                            ServerMessage::Response { response: ServerResponse::Connected { .. } } => {
                                write_frame(&mut stream, &Capabilities::only(capability).with_frame(reply))
                            }
                            ServerMessage::Response { response: ServerResponse::UpgradeChatResolved { session } } if named_resolution => {
                                let frame = NamedEnvelope::new(PROTOCOL_VERSION, request.request_id, proof.clone(), capability, session).unwrap();
                                write_frame(&mut stream, &frame.wire())
                            }
                            _ => write_frame(&mut stream, &reply),
                        };
                        if let Err(error) = result {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                            if replaceable_visibility
                                && matches!(&error, crate::terminal_ipc::FrameError::Io(io)
                                    if matches!(io.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset))
                            {
                                // The offscreen attachment queues replaceable visibility
                                // before Ready. A retired target drops that late handle,
                                // as a closing window drops every handle, shutting down
                                // its socket without awaiting this reply.
                                cancellations.fetch_add(1, Ordering::AcqRel);
                                let _ = visibility_canceled_tx.send(request.request_id);
                                break;
                            }
                            panic!("scripted client write for {requested}: {error}");
                        }
                    }
                }));
            }
            for client in clients {
                client.join().unwrap();
            }
        });
        Self {
            providers,
            resolutions,
            commands,
            connections,
            stopped,
            refuse_attachment,
            visibility_cancellations,
            visibility_canceled,
            worker: Some(worker),
        }
    }

    fn requests(&self) -> Vec<Session> {
        self.providers.lock().unwrap().clone()
    }

    fn resolutions(&self) -> Vec<Session> {
        self.resolutions.lock().unwrap().clone()
    }
}

impl Drop for ScriptedDaemon {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        for stream in self.connections.lock().unwrap().iter() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.worker.take().unwrap().join().unwrap();
    }
}

fn settle(app: &mut Cagents, task: Task<Message>) {
    settle_observing(app, task, |_, message| Some(message));
}

pub(super) fn settle_observing(
    app: &mut Cagents,
    task: Task<Message>,
    observe: impl FnMut(&mut Cagents, Message) -> Option<Message>,
) {
    settle_observing_at(app, "startup admission", task, observe);
}

fn settle_at(app: &mut Cagents, stage: &str, task: Task<Message>) {
    settle_observing_at(app, stage, task, |_, message| Some(message));
}

fn settle_observing_at(
    app: &mut Cagents,
    stage: &str,
    task: Task<Message>,
    mut observe: impl FnMut(&mut Cagents, Message) -> Option<Message>,
) {
    use cosmic::iced::futures::StreamExt;
    // Renderer initialization owns an executor. Build it before entering the
    // task executor; widget effects must not start a nested Tokio runtime.
    let renderer = crate::app::tests::headless_renderer();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut pending = VecDeque::from([task]);
        while let Some(task) = pending.pop_front() {
            let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
                continue;
            };
            while let Some(action) = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap_or_else(|error| panic!("{stage}: startup tasks did not settle: {error}"))
            {
                match action {
                    cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                        // Scope selection also schedules lifecycle/focus work.
                        // Drive those actual reducers, not only chat replies.
                        if let Some(message) = observe(app, message) {
                            if let Message::ChatUi(chat_ui::Action::UpdateRecoveryAnswered(
                                answer,
                            )) = &message
                            {
                                assert!(
                                    matches!(answer, Ok(crate::terminal_ipc::StartupState::Ready)),
                                    "the admission fixture's daemon is ready: {answer:?}"
                                );
                                // Execute the real answer reducer, but leave its
                                // recurring ten-second poll outside this finite
                                // admission drain. This daemon never refuses a
                                // start for update recovery, so nothing is released.
                                drop(app.update(message));
                            } else {
                                pending.push_back(app.update(message));
                            }
                        }
                    }
                    cosmic::iced::runtime::Action::Widget(mut operation) => {
                        use cosmic::iced::advanced::{
                            Layout, layout,
                            widget::{Tree, operation::Outcome},
                        };
                        let mut element = cosmic::Application::view(app);
                        let mut tree = Tree::new(element.as_widget());
                        let node = element.as_widget_mut().layout(
                            &mut tree,
                            &renderer,
                            &layout::Limits::new(
                                cosmic::iced::Size::ZERO,
                                cosmic::iced::Size::new(1600.0, 1200.0),
                            ),
                        );
                        loop {
                            element.as_widget_mut().operate(
                                &mut tree,
                                Layout::new(&node),
                                &renderer,
                                &mut operation,
                            );
                            match operation.finish() {
                                Outcome::Chain(next) => operation = next,
                                _ => break,
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    });
}

fn cached_chat() -> (Cagents, ChannelId, ChannelId, Pane, uuid::Uuid) {
    let (mut app, active, hidden, mut pane) = fixture();
    // Navigation schedules the configured offscreen maintenance grace. Keep
    // it bounded in this fixture while still executing its real reducer;
    // provider admission retains its independent five-second timeout.
    app.settings.hibernation_delay_ms = 0;
    app.lifecycle = LifecycleManager::new(LifecycleBudget {
        max_hot_cards: app.settings.max_hot_cards,
        offscreen_grace: Duration::ZERO,
    });
    let identity = app.workspace_model.identity;
    pane.kind = CardKind::Chat(Session {
        id: TerminalId::new(),
        launch: Launch {
            provider: crate::agent::Provider::Claude,
            session_id: Some("00000000-0000-4000-8000-000000000001".into()),
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: vec![],
                working_directory: PathBuf::from("/fixture-project"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
        proof: Some(HostSessionProof {
            host_session_id: "old-host".into(),
            boot_id: "boot".into(),
            host_incarnation: "old-incarnation".into(),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    let durable = Arc::make_mut(&mut app.durable);
    durable.workspace_model_identity = Some(identity);
    durable.active_channel = Some(active);
    durable
        .channels
        .iter_mut()
        .find(|c| c.id == hidden)
        .unwrap()
        .cards
        .push(pane.id);
    durable.cards.push(CardState {
        id: pane.id,
        generation: durable.generation,
        title: pane.title.clone(),
        width_fraction: pane.width_fraction,
        kind: pane.kind.clone(),
        existence: Existence::Open,
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views = State::for_workspace(&app.durable);
    app.workspace_model = crate::workspace_model::WorkspaceModel::default().into();
    (app, active, hidden, pane, identity)
}

fn model(
    identity: uuid::Uuid,
    active: ChannelId,
    hidden: ChannelId,
    view: View,
) -> crate::workspace_model::WorkspaceModel {
    crate::workspace_model::WorkspaceModel {
        identity,
        sequence: 1,
        channels: [active, hidden]
            .into_iter()
            .map(|id| crate::workspace_model::ModelChannel {
                id,
                repository: PathBuf::from("/fixture-project"),
                title: "view".into(),
                title_source: Default::default(),
                ordinal: 1,
                checkout: None,
                internal: false,
                agent_title: None,
            })
            .collect(),
        views: vec![View::empty(active), view],
        ..Default::default()
    }
}

/// Lists the project of [`model`]'s channels, as the registry does. A pane is
/// removed from no project the registry doesn't list. The snapshots leave it
/// out, so that applying one doesn't open a folder that isn't there.
fn list_project(app: &mut Cagents) {
    app.workspace_model.projects = vec![crate::workspace_model::ModelProject {
        repository: "/fixture-project".into(),
        name: "Fixture".into(),
        kind: Default::default(),
        ordinal: 1,
    }];
}

/// Drive the real initial-model and SeedView acknowledgement reducer routes.
/// A Connected metadata snapshot alone does not yet admit the cached pane.
fn admit(
    app: &mut Cagents,
    active: ChannelId,
    hidden: ChannelId,
    model: crate::workspace_model::WorkspaceModel,
) {
    let (tx, requests) = test_model_channel();
    app.workspace_model_tx = tx;
    let connected = app.apply_workspace_model_update(test_server::connected(model.clone()));
    settle(app, connected);
    let mut seeds = queued_seed_requests(&requests);
    for channel in [active, hidden] {
        if let Some(request) = seeds.remove(&Scope::Channel(channel)) {
            let applied = app.apply_workspace_model_update(seeded_view(request, &model, &model));
            settle(app, applied);
        }
    }
}

#[test]
fn retired_cached_shared_chat_executes_no_provider_start() {
    if isolated("retired_cached_shared_chat_executes_no_provider_start") {
        return;
    }
    let daemon = ScriptedDaemon::start();
    let (mut app, active, hidden, pane, identity) = cached_chat();
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert!(
        daemon.requests().is_empty(),
        "the cache must not admit provider effects before the initial model"
    );
    let mut view = View::empty(hidden);
    view.retired.push(pane.id);
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(
        daemon.requests().is_empty(),
        "a canonical tombstone must not leave an unreachable provider"
    );
}

#[test]
fn authoritative_offscreen_chat_executes_exact_descriptor_once() {
    if isolated("authoritative_offscreen_chat_executes_exact_descriptor_once") {
        return;
    }
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let CardKind::Chat(canonical) = &mut pane.kind else {
        unreachable!()
    };
    canonical.launch.recipe.arguments = vec!["--permission-mode=plan".into()];
    let expected = current_owner(&mut pane);
    let daemon = ScriptedDaemon::with_owner(expected.clone());
    app.chat_ui =
        chat_ui::State::with_drafts(HashMap::from([(pane.id, "Deferred shared draft".into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert!(daemon.requests().is_empty());
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1,
        "admit even an offscreen chat exactly once"
    );
    assert_eq!(requests[0].id, expected.id);
    assert_eq!(
        requests[0].launch, expected.launch,
        "the authoritative descriptor replaces the cache before effects"
    );
    assert_eq!(requests[0], expected);
    assert!(daemon.resolutions().is_empty());
    let repeated = app.reconcile_shared_views();
    settle(&mut app, repeated);
    assert_eq!(daemon.requests().len(), 1);
    assert_eq!(app.durable.active_channel, Some(active));
    assert_eq!(
        app.persistent_workspace()
            .chat_drafts
            .values()
            .find(|text| text.as_str() == "Deferred shared draft")
            .map(String::as_str),
        Some("Deferred shared draft")
    );
}

#[test]
fn local_only_cached_chat_still_restores_and_preserves_its_draft() {
    if isolated("local_only_cached_chat_still_restores_and_preserves_its_draft") {
        return;
    }
    let (mut app, _, _, mut pane, _) = cached_chat();
    let expected = current_owner(&mut pane);
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    let daemon = ScriptedDaemon::with_owner(expected.clone());
    Arc::make_mut(&mut app.durable)
        .local_only_cards
        .insert(pane.id);
    app.shared_views = State::for_workspace(&app.durable);
    app.chat_ui =
        chat_ui::State::with_drafts(HashMap::from([(pane.id, "Unsent original draft".into())]));
    assert!(
        app.shared_views.attached.contains(&pane.id),
        "local-only may also be present in the cached shared set"
    );
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1,
        "local-only restoration does not wait for a registry"
    );
    assert_eq!(
        requests[0].id,
        match &pane.kind {
            CardKind::Chat(session) => session.id,
            _ => unreachable!(),
        }
    );
    assert_eq!(requests[0], expected);
    assert!(daemon.resolutions().is_empty());
    assert_eq!(
        app.persistent_workspace()
            .chat_drafts
            .get(&pane.id)
            .map(String::as_str),
        Some("Unsent original draft")
    );
}

fn visible_text(app: &Cagents, card: CardId) -> String {
    element_text(app.chat_view(card))
}

/// Each button `card`'s chat draws, by its accessible name, and whether it
/// can be pressed.
fn accessible_buttons(app: &Cagents, card: CardId) -> Vec<(String, bool)> {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    use iced_accessibility::accesskit::Role;
    let mut element = app.chat_view(card);
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(900.0, 980.0),
        ),
    );
    let accessible = element.as_widget().a11y_nodes(
        Layout::new(&node),
        &tree,
        cosmic::iced::mouse::Cursor::Unavailable,
    );
    accessible
        .root()
        .iter()
        .chain(accessible.children())
        .map(iced_accessibility::A11yNode::node)
        .filter(|node| node.role() == Role::Button)
        .filter_map(|node| Some((node.label()?.to_owned(), !node.is_disabled())))
        .collect()
}

fn element_text(mut element: cosmic::Element<'_, Message>) -> String {
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: cosmic::iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let renderer = crate::app::tests::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(
            cosmic::iced::Size::ZERO,
            cosmic::iced::Size::new(900.0, 980.0),
        ),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
    texts.0.join("\n")
}

#[test]
fn retired_cached_draft_stays_readable_and_cannot_start_provider() {
    if isolated("retired_cached_draft_stays_readable_and_cannot_start_provider") {
        return;
    }
    let daemon = ScriptedDaemon::start();
    let (mut app, active, hidden, pane, identity) = cached_chat();
    let text = "Never sent\nKeep exact spaces  ";
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, text.into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.retired.push(pane.id);
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    assert!(app.chat_awaiting_admission(pane.id));
    let visible = visible_text(&app, pane.id);
    assert!(
        visible.contains(text) && visible.contains("Saved draft"),
        "{visible}"
    );
    let buttons = accessible_buttons(&app, pane.id);
    assert!(
        buttons.contains(&("Copy saved draft".to_owned(), true)),
        "the saved draft can be copied: {buttons:?}"
    );
    assert!(
        !visible.contains("Closed in another window"),
        "cache is not closure proof"
    );
    let target = match app.cards.get(&pane.id).unwrap() {
        CardRuntime::Chat(runtime) => runtime.target,
        _ => panic!("saved draft must have a readable runtime"),
    };
    for action in [
        chat_ui::Action::Reconnect(target),
        chat_ui::Action::StartFresh(pane.id),
        chat_ui::Action::Switch(pane.id),
        chat_ui::Action::Submit(target, crate::chat::PromptMode::Send),
    ] {
        let task = app.handle_chat_ui(action);
        settle(&mut app, task);
    }
    assert!(daemon.requests().is_empty());
    assert!(app.durable.pending_chat_admissions.contains_key(&pane.id));
    let saved = app.persistent_workspace();
    assert_eq!(
        saved.chat_drafts.get(&pane.id).map(String::as_str),
        Some(text)
    );
    let disk = tempfile::tempdir().unwrap();
    let store = crate::persistence::StateStore::open(
        disk.path().join("state.sqlite"),
        crate::model::BootId::new("startup-test"),
    )
    .unwrap();
    store
        .save_workspace(
            &saved,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let loaded = store.load_workspace(saved.id, None).unwrap().unwrap();
    assert_eq!(
        loaded.pending_chat_admissions,
        saved.pending_chat_admissions
    );
    let (mut restored, _, _, _, _) = cached_chat();
    restored.chat_ui = chat_ui::State::with_drafts(loaded.chat_drafts.clone());
    restored.durable = Arc::new(loaded);
    restored.shared_views = State::for_workspace(&restored.durable);
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.workspace_model = Default::default();
    let task = restored.initialize_runtimes();
    settle(&mut restored, task);
    assert!(restored.chat_awaiting_admission(pane.id));
    assert!(visible_text(&restored, pane.id).contains(text));
    assert!(
        daemon.requests().is_empty(),
        "save/load must not turn retained text into provider admission"
    );
    let select = restored.select_channel(hidden);
    settle(&mut restored, select);
    let close = restored.begin_chat_close(pane.id);
    settle(&mut restored, close);
    assert!(
        daemon.requests().is_empty(),
        "closing saved text cannot retire its unadmitted source"
    );
    assert!(!restored.card_state(pane.id).unwrap().existence.is_open());
    assert!(
        !restored
            .durable
            .pending_chat_admissions
            .contains_key(&pane.id)
    );

    // Closed from another channel, it goes the same way and keeps its text.
    assert!(!app.workspace.order().any(|card| card == pane.id));
    let close = app.begin_chat_close(pane.id);
    settle(&mut app, close);
    assert!(daemon.requests().is_empty());
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(!app.durable.pending_chat_admissions.contains_key(&pane.id));
    assert_eq!(
        app.durable
            .kept_chat_drafts
            .get(&pane.id)
            .map(|kept| kept.text.as_str()),
        Some(text)
    );
    assert!(
        app.recently_closed
            .iter()
            .any(|(card, _)| card.id == pane.id),
        "it can be reopened"
    );
}

/// The managed agent behind `pane`, reporting the same chat under a later
/// boot's proof than the pane saved, as after an unclean restart.
fn stale_agent(pane: &Pane, channel: ChannelId) -> crate::agent_execution::Agent {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Target};
    let CardKind::Chat(mut reported) = pane.kind.clone() else {
        unreachable!()
    };
    reported.proof.as_mut().unwrap().boot_id = "a later boot".into();
    Agent {
        id: crate::model::AgentId::from_uuid(pane.id.as_uuid()),
        name: None,
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: PathBuf::from("/fixture-project"),
                directory: PathBuf::from("/fixture-project"),
                placement: Some(Placement::Channel(channel)),
            },
            surface: Default::default(),
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(channel),
        session: Some(HostedSession::Chat(reported)),
        console: None,
        created_ms: 0,
        closed: false,
    }
}

/// A cached chat in the shown channel whose managed agent reports a later
/// boot than the pane's saved proof, admitted so the pane is fenced.
fn fenced_managed_chat_app(
    text: &str,
) -> (
    Cagents,
    ChannelId,
    Pane,
    crate::workspace_model::WorkspaceModel,
) {
    let (mut app, active, hidden, pane, identity) = cached_chat();
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, text.into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let agent = stale_agent(&pane, hidden);
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    let mut model = model(identity, active, hidden, view);
    model.agents = vec![agent];
    admit(&mut app, active, hidden, model.clone());
    assert!(app.shared_views.quarantined.contains(&pane.id));
    (app, hidden, pane, model)
}

fn fenced_managed_chat(
    text: &str,
) -> (
    ScriptedDaemon,
    Cagents,
    ChannelId,
    Pane,
    crate::workspace_model::WorkspaceModel,
) {
    let daemon = ScriptedDaemon::start();
    let (app, hidden, pane, model) = fenced_managed_chat_app(text);
    (daemon, app, hidden, pane, model)
}

/// Closes a fenced managed chat while its agent stays open without a pane,
/// then begins resuming its saved conversation so the new pane attaches to
/// that agent with `Intent::Restore`.
fn resume_agent_left_without_pane(
    text: &str,
) -> (
    tempfile::TempDir,
    Cagents,
    ChannelId,
    CardId,
    CardId,
    Session,
    Session,
) {
    let (mut app, hidden, pane, mut model) = fenced_managed_chat_app(text);
    let (publisher, _requests) = super::test_model_channel();
    app.workspace_model_tx = publisher;
    let task = app.update(Message::CloseCard(pane.id));
    settle(&mut app, task);
    let checkout = tempfile::tempdir().unwrap();
    let CardKind::Chat(mut source) = pane.kind.clone() else {
        unreachable!()
    };
    source.launch.recipe.working_directory = checkout.path().to_path_buf();
    let entry = crate::persistence::SavedConversation {
        card: pane.id,
        title: pane.title.clone(),
        session: source.clone(),
        open: false,
        updated_at_unix_ms: 1,
    };
    let Some(crate::agent_execution::HostedSession::Chat(running)) = &mut model.agents[0].session
    else {
        unreachable!()
    };
    running.launch.recipe.working_directory = checkout.path().to_path_buf();
    let running = running.clone();
    for view in &mut model.views {
        if view.panes.iter().any(|held| held.id == pane.id) {
            view.panes.clear();
            view.retired.push(pane.id);
            view.revision += 1;
        }
    }
    model.sequence += 1;
    let read = app
        .apply_workspace_model_update(crate::app::workspace_model_sync::ModelUpdate::Read(model));
    settle(&mut app, read);
    list_project(&mut app);
    drop(app.resume_saved_conversation(entry));
    let resumed = app.workspace.focused().unwrap();
    assert_eq!(
        app.chat_start_intent_for_test(resumed),
        Some(crate::chat::Intent::Restore)
    );
    (checkout, app, hidden, pane.id, resumed, source, running)
}

#[test]
fn fenced_managed_chat_keeps_its_text_and_closes_without_stopping_a_session() {
    if isolated("fenced_managed_chat_keeps_its_text_and_closes_without_stopping_a_session") {
        return;
    }
    let text = "Unsent text beside a stale session";
    let (daemon, mut app, hidden, pane, mut model) = fenced_managed_chat(text);
    let (publisher, _requests) = super::test_model_channel();
    app.workspace_model_tx = publisher;
    assert!(app.chat_awaiting_admission(pane.id));
    let visible = visible_text(&app, pane.id);
    assert!(
        visible.contains(text)
            && visible.contains(crate::app::shared_views::FENCED_PANE_EXPLANATION)
            && visible.contains("Agent connection unavailable")
            && visible.contains("Close"),
        "{visible}"
    );
    // The tab's close button routes a chat through the chat close. A fenced
    // pane closes like any other, but no session is asked to stop.
    let task = app.update(Message::CloseCard(pane.id));
    settle(&mut app, task);
    assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    assert!(!app.workspace.order().any(|id| id == pane.id));
    // What showed the pane forgets it as it closes.
    crate::app::projection_oracle::assert_projected(&mut app);
    assert!(!app.durable.pending_chat_admissions.contains_key(&pane.id));
    assert!(
        app.recently_closed
            .iter()
            .any(|(card, _)| card.id == pane.id)
    );
    assert!(app.shared_views.pending.iter().any(|(_, scope, change)| {
        *scope == Scope::Channel(hidden)
            && matches!(change, Change::RemoveSource { before, .. } if before == &pane)
    }));
    // Snapshots that still hold it before the removal is acknowledged leave
    // it closed.
    for _ in 0..2 {
        model.sequence += 1;
        let read = app.apply_workspace_model_update(
            crate::app::workspace_model_sync::ModelUpdate::Read(model.clone()),
        );
        settle(&mut app, read);
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        assert!(!app.workspace.order().any(|id| id == pane.id));
    }
    assert!(
        daemon.requests().is_empty(),
        "a fenced pane must not reconnect or close its stale session"
    );

    // Its agent runs on without a pane, so resuming its conversation goes to
    // it, with what the closed pane had not sent. A conversation whose folder
    // is gone would open as history instead.
    let checkout = tempfile::tempdir().unwrap();
    let CardKind::Chat(mut source) = pane.kind.clone() else {
        unreachable!()
    };
    source.launch.recipe.working_directory = checkout.path().to_path_buf();
    let entry = crate::persistence::SavedConversation {
        card: pane.id,
        title: pane.title.clone(),
        session: source.clone(),
        open: false,
        updated_at_unix_ms: 1,
    };
    let Some(crate::agent_execution::HostedSession::Chat(running)) = &mut model.agents[0].session
    else {
        unreachable!()
    };
    running.launch.recipe.working_directory = checkout.path().to_path_buf();
    let running = running.clone();
    for view in &mut model.views {
        if view.panes.iter().any(|held| held.id == pane.id) {
            view.panes.clear();
            view.retired.push(pane.id);
            view.revision += 1;
        }
    }
    model.sequence += 1;
    let read = app
        .apply_workspace_model_update(crate::app::workspace_model_sync::ModelUpdate::Read(model));
    settle(&mut app, read);
    drop(app.resume_saved_conversation(entry));
    let resumed = app.workspace.focused().unwrap();
    assert_ne!(resumed, pane.id);
    let CardKind::Chat(session) = &app.card_state(resumed).unwrap().kind else {
        panic!("the conversation opens in a chat pane");
    };
    assert_ne!(session.proof, source.proof);
    assert_eq!(session, &running);
    // The daemon refuses to start a conversation that it already runs.
    assert_eq!(
        app.chat_start_intent_for_test(resumed),
        Some(crate::chat::Intent::Restore)
    );
    assert_eq!(app.draft_to_keep(resumed, None).text, text);
}

#[test]
fn resuming_agent_whose_chat_is_gone_from_same_service_falls_back_to_ordinary_resume() {
    if isolated("resuming_agent_whose_chat_is_gone_from_same_service_falls_back_to_ordinary_resume")
    {
        return;
    }
    let daemon = ScriptedDaemon::start();
    let text = "Unsent text beside a gone agent chat";

    // Both refusals the same background service returns when nothing hosts
    // the open agent's chat fall back once to resuming the saved conversation
    // the ordinary way, keeping the draft and never looping.
    for missing_message in [
        "Exact native chat not found; only saved read-only history can be reattached without a resident actor",
        "The actor belongs to a managed agent; use its supported owned-agent close operation",
    ] {
        let (_checkout, mut app, hidden, fenced, attached, source, running) =
            resume_agent_left_without_pane(text);
        let refusal = crate::chat::StartFailure {
            message: missing_message.into(),
            recovery: crate::chat::Recovery::Blocked,
        };
        let reply = chat_ui::failed_chat_start_message(&app, attached, refusal.clone());
        drop(app.update(reply));

        let fallback = app.workspace.focused().unwrap();
        assert_ne!(fallback, attached);
        assert_ne!(fallback, fenced);
        assert!(!app.card_state(attached).unwrap().existence.is_open());
        assert!(!app.workspace.order().any(|id| id == attached));
        assert!(
            !app.recently_closed
                .iter()
                .any(|(card, _)| card.id == attached),
            "the replaced attach attempt must not appear in recently closed"
        );
        assert!(
            app.durable
                .channels
                .iter()
                .any(|channel| channel.id == hidden && channel.cards.contains(&fallback)),
            "fallback stays in the pane's channel without emptying it"
        );
        let CardKind::Chat(session) = &app.card_state(fallback).unwrap().kind else {
            panic!("fallback opens in a chat pane");
        };
        assert_ne!(session.id, running.id);
        assert_eq!(session.proof, None);
        assert_eq!(session.launch, source.launch);
        assert_eq!(
            app.chat_start_intent_for_test(fallback),
            Some(crate::chat::Intent::Start)
        );
        assert!(!app.chat_retry_blocked(fallback));
        assert_eq!(app.draft_to_keep(fallback, None).text, text);

        // A second refusal on the ordinary resume must not loop.
        let again = chat_ui::failed_chat_start_message(&app, fallback, refusal);
        drop(app.update(again));
        assert_eq!(app.workspace.focused(), Some(fallback));
        assert!(app.card_state(fallback).unwrap().existence.is_open());
        assert!(app.chat_retry_blocked(fallback));
    }

    // A refusal for an explicit close tombstone / live cleanup attachment on
    // the same service must NOT fall back to starting another process.
    let (_checkout, mut app, _hidden, _fenced, attached, _source, _running) =
        resume_agent_left_without_pane(text);
    let cleanup_refusal = crate::chat::StartFailure {
        message: "This conversation is not a running recoverable cleanup attachment".into(),
        recovery: crate::chat::Recovery::Blocked,
    };
    let reply = chat_ui::failed_chat_start_message(&app, attached, cleanup_refusal);
    drop(app.update(reply));
    assert_eq!(app.workspace.focused(), Some(attached));
    assert!(app.card_state(attached).unwrap().existence.is_open());
    assert!(app.blocked_failure(attached).is_some());
    assert!(daemon.requests().is_empty());
}

#[test]
fn retained_agent_attach_fallback_preserves_draft_and_queue_across_preparation() {
    if isolated("retained_agent_attach_fallback_preserves_draft_and_queue_across_preparation") {
        return;
    }
    let _daemon = ScriptedDaemon::start();
    let text = "Unsent retained draft";
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let pane_session_id = {
        let CardKind::Chat(session) = &mut pane.kind else {
            unreachable!()
        };
        session.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor {
            protocol: crate::chat::NativeContinuity::RETAINED_ACTOR_PROTOCOL,
        };
        session.id
    };
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    let queue_key: crate::model::ExitedQueueKey = (pane_session_id, [7; 32]);
    Arc::make_mut(&mut app.durable)
        .returned_chat_queues
        .entry(pane.id)
        .or_default()
        .insert(queue_key, Some(pane.id));
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, text.into())]))
        .with_waiting_messages(HashMap::from([(
            pane.id,
            crate::model::SavedQueue {
                messages: vec![crate::chat::QueuedMessage {
                    id: "queued-1".into(),
                    text: "Queued follow-up".into(),
                    editable: true,
                    delivery: Default::default(),
                    attachments: Vec::new(),
                }],
                stopped: true,
                ..crate::model::SavedQueue::default()
            },
        )]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);

    let agent = stale_agent(&pane, hidden);
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    let mut model = model(identity, active, hidden, view);
    model.agents = vec![agent];
    admit(&mut app, active, hidden, model.clone());

    let (publisher, _requests) = super::test_model_channel();
    app.workspace_model_tx = publisher;
    let close = app.update(Message::CloseCard(pane.id));
    settle(&mut app, close);

    let checkout = tempfile::tempdir().unwrap();
    let CardKind::Chat(mut source) = pane.kind.clone() else {
        unreachable!()
    };
    source.launch.recipe.working_directory = checkout.path().to_path_buf();
    let entry = crate::persistence::SavedConversation {
        card: pane.id,
        title: pane.title.clone(),
        session: source.clone(),
        open: false,
        updated_at_unix_ms: 1,
    };
    let Some(crate::agent_execution::HostedSession::Chat(running)) = &mut model.agents[0].session
    else {
        unreachable!()
    };
    running.launch.recipe.working_directory = checkout.path().to_path_buf();
    for view in &mut model.views {
        if view.panes.iter().any(|held| held.id == pane.id) {
            view.panes.clear();
            view.retired.push(pane.id);
            view.revision += 1;
        }
    }
    model.sequence += 1;
    let read = app
        .apply_workspace_model_update(crate::app::workspace_model_sync::ModelUpdate::Read(model));
    settle(&mut app, read);
    list_project(&mut app);

    drop(app.resume_saved_conversation(entry));
    let attached = app.workspace.focused().unwrap();
    assert_eq!(
        app.chat_start_intent_for_test(attached),
        Some(crate::chat::Intent::Restore)
    );
    assert_eq!(
        app.durable
            .returned_chat_queues
            .get(&pane.id)
            .and_then(|queues| queues.get(&queue_key)),
        Some(&Some(attached))
    );

    let refusal = crate::chat::StartFailure {
        message: "Exact native chat not found; only saved read-only history can be reattached without a resident actor".into(),
        recovery: crate::chat::Recovery::Blocked,
    };
    let reply = chat_ui::failed_chat_start_message(&app, attached, refusal);
    drop(app.update(reply));

    let fallback = app.workspace.focused().unwrap();
    assert_ne!(fallback, attached);
    assert_ne!(fallback, pane.id);
    assert!(app.reopen_pending(fallback));
    assert!(!app.card_state(attached).unwrap().existence.is_open());

    // While preparation is in flight, the unsaved reopening card is absent
    // from persistent_workspace(), so draft, waiting queue, and
    // returned_chat_queues stay persisted at pane.id on disk.
    let saved = app.persistent_workspace();
    assert!(!saved.cards.iter().any(|card| card.id == fallback));
    assert!(!saved.kept_chat_drafts.contains_key(&attached));
    let kept = saved
        .kept_chat_drafts
        .get(&pane.id)
        .expect("draft and queue must stay saved at origin while preparing");
    assert_eq!(kept.text, text);
    assert_eq!(kept.waiting.len(), 1);
    assert_eq!(kept.waiting[0].text, "Queued follow-up");
    assert_eq!(
        saved
            .returned_chat_queues
            .get(&pane.id)
            .and_then(|queues| queues.get(&queue_key)),
        Some(&Some(pane.id))
    );

    // Once preparation answers, start_reopened delivers draft, waiting queue,
    // and returned_chat_queues to the fallback card.
    let mut prepared = source;
    prepared.id = TerminalId::new();
    prepared.proof = None;
    prepared.terminal = None;
    prepared.owned_codex_listener = None;
    prepared.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    drop(app.answer_reopening(fallback, Ok(Some(Box::new(prepared)))));

    assert!(!app.reopen_pending(fallback));
    assert_eq!(
        app.chat_start_intent_for_test(fallback),
        Some(crate::chat::Intent::Start)
    );
    let kept_now = app.draft_to_keep(fallback, None);
    assert_eq!(kept_now.text, text);
    assert_eq!(kept_now.waiting.len(), 1);
    assert_eq!(kept_now.waiting[0].text, "Queued follow-up");
    let saved_after = app.persistent_workspace();
    assert_eq!(
        saved_after.chat_drafts.get(&fallback).map(String::as_str),
        Some(text)
    );
    assert_eq!(
        saved_after
            .chat_waiting_messages
            .get(&fallback)
            .map(|queue| queue.messages.len()),
        Some(1)
    );
    assert_eq!(
        saved_after
            .returned_chat_queues
            .get(&pane.id)
            .and_then(|queues| queues.get(&queue_key)),
        Some(&Some(fallback))
    );
}

/// The saved page is shown while the attach is under way, and what was sent
/// or written on it goes along to the chat that opens instead.
#[test]
fn missing_agent_attach_fallback_takes_along_what_its_page_holds() {
    if isolated("missing_agent_attach_fallback_takes_along_what_its_page_holds") {
        return;
    }
    let _daemon = ScriptedDaemon::start();
    let (_checkout, mut app, _hidden, _fenced, attached, _source, _running) =
        resume_agent_left_without_pane("Sent on the page");
    chat_ui::send_on_page_for_test(&mut app, attached, "Written after it");
    let refusal = crate::chat::StartFailure {
        message: "Exact native chat not found; only saved read-only history can be reattached without a resident actor".into(),
        recovery: crate::chat::Recovery::Blocked,
    };
    let reply = chat_ui::failed_chat_start_message(&app, attached, refusal);
    drop(app.update(reply));

    assert!(!app.card_state(attached).unwrap().existence.is_open());
    let fallback = app.workspace.focused().unwrap();
    assert_ne!(fallback, attached);
    assert_eq!(
        app.chat_start_intent_for_test(fallback),
        Some(crate::chat::Intent::Start)
    );
    assert_eq!(
        app.draft_to_keep(fallback, None).text,
        "Sent on the page\nWritten after it"
    );
}

/// It is the same conversation, so a draft that may have been sent before is
/// not offered as one that wasn't.
#[test]
fn missing_agent_attach_fallback_keeps_the_doubt_about_its_pages_draft() {
    if isolated("missing_agent_attach_fallback_keeps_the_doubt_about_its_pages_draft") {
        return;
    }
    let _daemon = ScriptedDaemon::start();
    let text = "Perhaps sent already";
    let (_checkout, mut app, _hidden, _fenced, attached, _source, _running) =
        resume_agent_left_without_pane(text);
    chat_ui::page_with_doubted_draft_for_test(&mut app, attached);
    assert!(app.draft_to_keep(attached, None).sending);
    let refusal = crate::chat::StartFailure {
        message: "Exact native chat not found; only saved read-only history can be reattached without a resident actor".into(),
        recovery: crate::chat::Recovery::Blocked,
    };
    let reply = chat_ui::failed_chat_start_message(&app, attached, refusal);
    drop(app.update(reply));

    let fallback = app.workspace.focused().unwrap();
    assert_ne!(fallback, attached);
    let kept = app.draft_to_keep(fallback, None);
    assert_eq!(kept.text, text);
    assert!(kept.sending);
}

#[test]
fn missing_agent_attach_fallback_preserves_other_pane_focus_and_active_channel() {
    if isolated("missing_agent_attach_fallback_preserves_other_pane_focus_and_active_channel") {
        return;
    }
    let _daemon = ScriptedDaemon::start();
    let text = "Unsent text kept without stealing focus";
    let refusal = crate::chat::StartFailure {
        message: "Exact native chat not found; only saved read-only history can be reattached without a resident actor".into(),
        recovery: crate::chat::Recovery::Blocked,
    };

    // Same strip: user focused another pane while Intent::Restore was in flight.
    {
        let (checkout, mut app, hidden, _fenced, attached, _source, _running) =
            resume_agent_left_without_pane(text);
        let other_session = app
            .new_draft_session(
                crate::agent::Provider::Claude,
                checkout.path().to_path_buf(),
            )
            .unwrap();
        let (other, open_other) =
            app.insert_resumed_chat_card(other_session, None, None, None, None, false);
        drop(open_other);
        assert_eq!(app.workspace.focused(), Some(other));
        assert_eq!(app.durable.focused, Some(other));

        let reply = chat_ui::failed_chat_start_message(&app, attached, refusal.clone());
        drop(app.update(reply));

        assert!(!app.card_state(attached).unwrap().existence.is_open());
        let fallback = app.workspace.order().find(|&id| id != other).unwrap();
        assert_ne!(fallback, attached);
        assert_eq!(app.workspace.focused(), Some(other));
        assert_eq!(app.durable.focused, Some(other));
        assert_eq!(app.durable.active_channel, Some(hidden));
        assert_eq!(
            app.chat_start_intent_for_test(fallback),
            Some(crate::chat::Intent::Start)
        );
        assert_eq!(app.draft_to_keep(fallback, None).text, text);
    }

    // Different channel: user switched away while Intent::Restore was in flight.
    {
        let (_checkout, mut app, hidden, fenced, attached, _source, _running) =
            resume_agent_left_without_pane(text);
        let active = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id != hidden)
            .unwrap();
        let project = active.project_id;
        let active = active.id;
        // A channel opens in its project's folder, which the sidebar knows.
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                crate::repository::RepositoryId::new(),
                "Fixture".into(),
                "/fixture-project".into(),
                vec![crate::sidebar::SidebarWorktree::from_durable(
                    crate::model::WorktreeId::new(),
                    "/fixture-project".into(),
                    None,
                )],
                vec![],
            ));
        drop(app.navigate_to_channel(active));
        assert_eq!(app.durable.active_channel, Some(active));
        assert!(!app.workspace.order().any(|id| id == attached));

        let reply = chat_ui::failed_chat_start_message(&app, attached, refusal);
        drop(app.update(reply));

        assert_eq!(app.durable.active_channel, Some(active));
        assert!(!app.card_state(attached).unwrap().existence.is_open());
        let hidden_channel = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == hidden)
            .unwrap();
        let fallback = *hidden_channel
            .cards
            .iter()
            .find(|&&id| id != attached && id != fenced)
            .unwrap();
        assert_eq!(hidden_channel.focused, Some(fallback));
        assert!(!app.workspace.order().any(|id| id == fallback));
        assert_eq!(
            app.chat_start_intent_for_test(fallback),
            Some(crate::chat::Intent::Start)
        );
        assert_eq!(app.draft_to_keep(fallback, None).text, text);
    }
}

#[test]
fn missing_agent_attach_fallback_bails_quietly_when_card_closing_or_unremovable() {
    if isolated("missing_agent_attach_fallback_bails_quietly_when_card_closing_or_unremovable") {
        return;
    }
    let _daemon = ScriptedDaemon::start();
    let text = "Unsent text on guarded attach";
    let refusal = crate::chat::StartFailure {
        message: "Exact native chat not found; only saved read-only history can be reattached without a resident actor".into(),
        recovery: crate::chat::Recovery::Blocked,
    };

    // Card itself is already pending_close: must not spawn a replacement.
    {
        let (_checkout, mut app, hidden, _fenced, attached, _source, _running) =
            resume_agent_left_without_pane(text);
        app.workspace.request_close(attached).unwrap();
        assert!(
            app.workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting == attached)
        );
        let cards_before = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == hidden)
            .unwrap()
            .cards
            .clone();
        let reply = chat_ui::failed_chat_start_message(&app, attached, refusal.clone());
        drop(app.update(reply));
        assert!(app.card_state(attached).unwrap().existence.is_open());
        assert!(app.blocked_failure(attached).is_some());
        assert_eq!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == hidden)
                .unwrap()
                .cards,
            cards_before
        );
    }

    // Shared removal unavailable: quiet bail-out leaves no close-refused notice
    // and leaks no removals or detached_closes state.
    {
        let (_checkout, mut app, _hidden, _fenced, attached, _source, _running) =
            resume_agent_left_without_pane(text);
        app.shared_views.pending.clear();
        app.shared_views.attached.insert(attached);
        // A view may still come to list it.
        app.shared_views.unqueued_creations.insert(attached);
        app.status = None;
        assert!(!app.try_prepare_shared_removal_quietly(attached));
        assert!(app.status.is_none());
        assert!(!app.shared_views.removals.contains_key(&attached));
        assert!(!app.shared_views.detached_closes.contains_key(&attached));

        let reply = chat_ui::failed_chat_start_message(&app, attached, refusal);
        drop(app.update(reply));
        assert!(app.card_state(attached).unwrap().existence.is_open());
        assert!(app.blocked_failure(attached).is_some());
        assert!(!app.shared_views.removals.contains_key(&attached));
        assert!(!app.shared_views.detached_closes.contains_key(&attached));
        assert!(
            app.status
                .as_ref()
                .is_none_or(|notice| !notice.message.contains("couldn't be closed")),
            "bail-out must not report a close refusal: {:?}",
            app.status.as_ref().map(|notice| &notice.message)
        );
    }
}

#[test]
fn closing_local_copy_of_fenced_pane_stays_local_until_canonical_proof_matches() {
    if isolated("closing_local_copy_of_fenced_pane_stays_local_until_canonical_proof_matches") {
        return;
    }
    let (mut app, active, hidden, mut canonical, identity) = cached_chat();
    let alias = canonical.id;
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    let text = "Unsent text on a local copy";
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(alias, text.into())]));
    canonical.id = CardId::new();
    let live = current_owner(&mut canonical);
    let live_id = live.id;
    let daemon = ScriptedDaemon::with_owner(live.clone());
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);

    let mut view = View::empty(hidden);
    view.panes.push(canonical.clone());
    let mut model = model(identity, active, hidden, view);
    model.agents = vec![stale_agent(&canonical, hidden)];
    admit(&mut app, active, hidden, model.clone());

    assert!(app.shared_views.quarantined.contains(&canonical.id));
    assert!(app.shared_views.quarantined.contains(&alias));
    assert!(app.card_state(alias).unwrap().existence.is_open());
    assert!(app.card_state(canonical.id).is_none());
    assert!(daemon.requests().is_empty());

    // Closing the local copy closes only that copy and publishes no shared
    // removal for the canonical pane.
    let (publisher, _requests) = super::test_model_channel();
    app.workspace_model_tx = publisher;
    let close = app.update(Message::CloseCard(alias));
    settle(&mut app, close);
    assert!(!app.card_state(alias).unwrap().existence.is_open());
    assert!(!app.workspace.order().any(|id| id == alias));
    assert!(
        !app.shared_views
            .pending
            .iter()
            .any(|(_, _, change)| matches!(change, Change::RemoveSource { .. })),
        "closing a local copy of an unconfirmed pane is not shared"
    );
    assert!(daemon.requests().is_empty());

    // Once the canonical pane's proof matches its agent, the real pane appears,
    // attaches, and closes normally.
    model.agents[0].session = Some(crate::agent_execution::HostedSession::Chat(live.clone()));
    model.sequence += 1;
    let read = app
        .apply_workspace_model_update(crate::app::workspace_model_sync::ModelUpdate::Read(model));
    settle(&mut app, read);
    assert!(app.shared_views.quarantined.is_empty());
    assert!(app.card_state(canonical.id).unwrap().existence.is_open());
    assert!(app.workspace.order().any(|id| id == canonical.id));
    assert!(!app.chat_awaiting_admission(canonical.id));
    assert_eq!(daemon.requests(), vec![live]);

    list_project(&mut app);
    drop(app.update(Message::CloseCard(canonical.id)));
    assert!(!app.card_state(canonical.id).unwrap().existence.is_open());
    assert!(!app.workspace.order().any(|id| id == canonical.id));
    assert!(app.shared_views.pending.iter().any(|(_, scope, change)| {
        *scope == Scope::Channel(hidden)
            && matches!(change, Change::RemoveSource { before, .. } if before == &canonical)
    }));
    assert!(
        app.durable
            .stopping_chats
            .iter()
            .any(|stopping| stopping.session.id == live_id)
    );
}

/// The occurrence recorded on #1922: after an unclean restart one managed
/// chat's pane and agent name the same chat under different proofs. Only that
/// pane is fenced. Its sibling in the same view is admitted and attaches, the
/// fenced pane starts nothing, and startup reports it rather than waiting.
#[test]
fn stale_managed_chat_is_fenced_alone_while_its_sibling_attaches() {
    if isolated("stale_managed_chat_is_fenced_alone_while_its_sibling_attaches") {
        return;
    }
    let (mut app, active, hidden, stale, identity) = cached_chat();
    let mut sibling = stale.clone();
    sibling.id = CardId::new();
    sibling.title = "Sibling".into();
    let CardKind::Chat(session) = &mut sibling.kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    session.launch.session_id = Some("00000000-0000-4000-8000-000000000002".into());
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .iter_mut()
        .find(|c| c.id == hidden)
        .unwrap()
        .cards
        .push(sibling.id);
    durable.cards.push(CardState {
        id: sibling.id,
        generation: durable.generation,
        title: sibling.title.clone(),
        width_fraction: sibling.width_fraction,
        kind: sibling.kind.clone(),
        existence: Existence::Open,
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views = State::for_workspace(&app.durable);
    // The registry's descriptor differs from this window's cache, so the
    // sibling attaches exactly what the shared view names.
    let CardKind::Chat(canonical) = &mut sibling.kind else {
        unreachable!()
    };
    canonical.launch.recipe.arguments = vec!["--permission-mode=plan".into()];
    let expected = current_owner(&mut sibling);
    let daemon = ScriptedDaemon::with_owner(expected.clone());
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(
        stale.id,
        "Text beside a stale session".into(),
    )]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.panes.push(stale.clone());
    view.panes.push(sibling.clone());
    let mut model = model(identity, active, hidden, view);
    model.agents = vec![stale_agent(&stale, hidden)];
    admit(&mut app, active, hidden, model.clone());

    assert_eq!(
        app.shared_views.quarantined,
        HashSet::from([stale.id]),
        "only the stale pane is fenced"
    );
    assert!(app.shared_views.blocked.is_empty());
    assert!(
        !app.chat_awaiting_admission(sibling.id),
        "the sibling is admitted beside the fenced pane"
    );
    assert!(app.chat_awaiting_admission(stale.id));
    assert_eq!(
        daemon.requests(),
        vec![expected],
        "only the sibling attaches; nothing is started for the stale pane"
    );
    // Repeated snapshots neither admit the stale pane nor attach it again.
    for _ in 0..2 {
        model.sequence += 1;
        let read = app.apply_workspace_model_update(
            crate::app::workspace_model_sync::ModelUpdate::Read(model.clone()),
        );
        settle(&mut app, read);
    }
    assert!(app.chat_awaiting_admission(stale.id));
    assert_eq!(daemon.requests().len(), 1);
    assert_eq!(
        app.card_state(stale.id).unwrap().kind,
        stale.kind,
        "the fenced pane keeps its saved descriptor"
    );
    // Offscreen fenced panes do not block startup readiness; when the channel
    // is active, startup qualification names the fenced pane instead of waiting.
    assert_eq!(app.startup_pending(), Ok(None));
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    let report = app.startup_pending().unwrap_err();
    assert!(report.contains("can't confirm"), "{report}");
    assert!(report.contains("Close it"), "{report}");
}

#[test]
fn fenced_pane_whose_attachment_failed_offers_no_retry() {
    if isolated("fenced_pane_whose_attachment_failed_offers_no_retry") {
        return;
    }
    // The pane failed to attach before a snapshot fenced it, as when the
    // daemon is replaced while the app runs.
    let (daemon, mut app, _, pane, _) = fenced_managed_chat("");
    app.cards
        .insert(pane.id, CardRuntime::Failed("connection lost".into()));
    // The pane body, not the chat view: a failed runtime is drawn there.
    let visible = element_text(app.card_view(pane.id, true, false));
    assert!(
        visible.contains("Agent connection unavailable")
            && visible.contains(crate::app::shared_views::FENCED_PANE_EXPLANATION)
            && !visible.contains("Try again")
            && !visible.contains("connection lost"),
        "{visible}"
    );
    // Retry also arrives from the inspector, outside the pane's own view.
    let task = app.update(Message::RetryCard(pane.id));
    settle(&mut app, task);
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Failed(_))
    ));
    assert!(app.card_state(pane.id).unwrap().existence.is_open());
    assert!(
        daemon.requests().is_empty(),
        "a fenced pane must not reattach or relaunch its stale session"
    );
    // Reconnect and Resume reach the chat start directly.
    let CardKind::Chat(session) = pane.kind.clone() else {
        unreachable!()
    };
    let task = app.start_chat(pane.id, session, crate::chat::Intent::Restore, None, false);
    settle(&mut app, task);
    assert!(daemon.requests().is_empty());
    assert!(
        format!("{:?}", app.status).contains("can't reconnect"),
        "{:?}",
        app.status
    );
}

#[test]
fn replacement_admission_keeps_old_draft_beside_exact_canonical_chat() {
    if isolated("replacement_admission_keeps_old_draft_beside_exact_canonical_chat") {
        return;
    }
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let original = pane.kind.clone();
    let CardKind::Chat(replacement) = &mut pane.kind else {
        unreachable!()
    };
    replacement.id = TerminalId::new();
    replacement.launch.session_id = Some("canonical-replacement-thread".into());
    let expected = current_owner(&mut pane);
    let daemon = ScriptedDaemon::with_owner(expected.clone());
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, "Old source only".into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    assert_eq!(daemon.requests().len(), 1);
    assert_eq!(daemon.requests()[0].id, expected.id);
    assert_eq!(daemon.requests()[0], expected);
    assert!(daemon.resolutions().is_empty());
    let saved = app.persistent_workspace();
    assert!(!saved.chat_drafts.contains_key(&pane.id));
    let copy = *saved
        .chat_drafts
        .iter()
        .find(|(_, text)| text.as_str() == "Old source only")
        .unwrap()
        .0;
    assert_ne!(copy, pane.id);
    assert_eq!(app.card_state(copy).unwrap().kind, original);
    assert!(app.chat_awaiting_admission(copy));
    assert!(
        app.workspace.card(copy).is_some(),
        "saved copy must be immediately reachable"
    );
    assert!(visible_text(&app, copy).contains("Old source only"));
    assert!(saved.pending_chat_admissions.contains_key(&copy));
    assert!(!saved.pending_chat_admissions.contains_key(&pane.id));
    let disk = tempfile::tempdir().unwrap();
    let store = crate::persistence::StateStore::open(
        disk.path().join("retained-copy.sqlite"),
        crate::model::BootId::new("replacement-startup"),
    )
    .unwrap();
    store
        .save_workspace(
            &saved,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let loaded = store.load_workspace(saved.id, None).unwrap().unwrap();
    let (mut restored, _, _, _, _) = cached_chat();
    restored.chat_ui = chat_ui::State::with_drafts(loaded.chat_drafts.clone());
    restored.durable = Arc::new(loaded);
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.shared_views = State::for_workspace(&restored.durable);
    restored.workspace_model = Default::default();
    let startup = restored.initialize_runtimes();
    settle(&mut restored, startup);
    assert!(restored.chat_awaiting_admission(copy));
    assert!(visible_text(&restored, copy).contains("Old source only"));
    assert_eq!(
        daemon.requests().len(),
        1,
        "a retained incompatible copy must stay inert after real storage roundtrip"
    );
}

#[test]
fn a_cached_draft_stays_on_the_pane_moved_with_its_proven_successor() {
    if isolated("a_cached_draft_stays_on_the_pane_moved_with_its_proven_successor") {
        return;
    }
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let predecessor = pane.clone();
    let CardKind::Chat(successor) = &mut pane.kind else {
        unreachable!()
    };
    let old = successor.id;
    successor.id = TerminalId::new();
    let expected = current_owner(&mut pane);
    let daemon = ScriptedDaemon::with_owner(expected.clone());
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.chat_ui =
        chat_ui::State::with_drafts(HashMap::from([(pane.id, "Unsent follow-up".into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);

    let mut view = View::empty(hidden);
    view.revision = 2;
    view.panes.push(pane.clone());
    view.chat_pane_successions
        .push(crate::workspace_model::views::ChatPaneSuccession {
            pane: pane.id,
            previous: old,
            current: expected.id,
        });
    let mut ahead = model(identity, active, hidden, view);
    // A destination read may arrive while the old scope still shows the
    // predecessor. It cannot reclaim the card or consume its draft.
    ahead.views[0].panes.push(predecessor);
    admit(&mut app, active, hidden, ahead);

    assert_eq!(daemon.requests(), vec![expected]);
    assert!(daemon.resolutions().is_empty());
    assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
    let saved = app.persistent_workspace();
    assert_eq!(
        saved.chat_drafts,
        HashMap::from([(pane.id, "Unsent follow-up".into())])
    );
    assert!(saved.pending_chat_admissions.is_empty());
}

#[test]
fn history_picker_does_not_focus_retained_unadmitted_cache() {
    if isolated("history_picker_does_not_focus_retained_unadmitted_cache") {
        return;
    }
    let daemon = ScriptedDaemon::start();
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let CardKind::Chat(session) = &mut pane.kind else {
        unreachable!()
    };
    session.launch.recipe.working_directory = PathBuf::from(std::env::var_os("HOME").unwrap());
    let saved_session = session.clone();
    app.card_state_mut(pane.id).unwrap().kind = pane.kind.clone();
    app.chat_ui =
        chat_ui::State::with_drafts(HashMap::from([(pane.id, "Retained source draft".into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.retired.push(pane.id);
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    let disk = tempfile::tempdir().unwrap();
    let store = crate::persistence::StateStore::open(
        disk.path().join("history.sqlite"),
        crate::model::BootId::new("history-startup"),
    )
    .unwrap();
    let saved = app.persistent_workspace();
    store
        .save_workspace(
            &saved,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let entry = store
        .saved_conversations()
        .unwrap()
        .into_iter()
        .find(|entry| entry.card == pane.id)
        .unwrap();
    assert!(
        entry.open,
        "actual saved history marks this retained local card open"
    );
    let task = app.resume_saved_conversation(entry);
    settle(&mut app, task);
    let requests = daemon.requests();
    assert_eq!(
        requests.len(),
        1,
        "actual picker dispatch must open history, not focus inert text"
    );
    assert_eq!(requests[0].launch, saved_session.launch);
    assert_ne!(requests[0].id, saved_session.id);
    assert!(app.chat_awaiting_admission(pane.id));
    assert!(
        app.persistent_workspace()
            .chat_drafts
            .values()
            .any(|text| text == "Retained source draft")
    );
}

#[test]
fn startup_gate_waits_for_shared_authority_and_requires_offscreen_attachment() {
    if isolated("startup_gate_waits_for_shared_authority_and_requires_offscreen_attachment") {
        return;
    }
    let (mut app, active, hidden, pane, identity) = cached_chat();
    let CardKind::Chat(expected) = &pane.kind else {
        unreachable!()
    };
    let expected = expected.clone();
    let mut canonical = expected.clone();
    canonical.proof = Some(scripted_proof());
    let daemon = ScriptedDaemon::with_attachment(
        Some(UpgradeScript {
            source: expected.clone(),
            canonical: canonical.clone(),
            refuse_lineage: false,
            attachable: Vec::new(),
        }),
        true,
    );
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert_eq!(app.startup_pane_check(), Ok(false));
    assert!(daemon.requests().is_empty());
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    let authoritative = model(identity, active, hidden, view);
    let connected = app.apply_workspace_model_update(test_server::connected(authoritative.clone()));
    settle(&mut app, connected);
    // Exact saved panes already have full authority in Connected. The
    // authenticated resolution/attachment is still required, and its refusal
    // below must retain the saved source and fail startup qualification.
    assert_eq!(daemon.requests().len(), 1);
    assert_eq!(daemon.requests()[0].launch, expected.launch);
    assert_eq!(daemon.requests()[0].id, expected.id);
    assert_eq!(daemon.requests(), vec![canonical]);
    assert_eq!(daemon.resolutions(), vec![expected.clone()]);
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Chat(expected),
        "a refused attachment must retain its saved source"
    );
    assert_eq!(app.durable.active_channel, Some(active));
    // Offscreen panes reconnect asynchronously without blocking `ready`.
    assert_eq!(
        app.startup_pane_check(),
        Ok(true),
        "a refused offscreen attachment does not block ready for the active scope"
    );
    // When the pane's own channel is active, startup qualification reports it.
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    assert!(
        app.startup_pane_check().is_err(),
        "a refused visible attachment cannot qualify"
    );
    app.cards.remove(&pane.id);
    assert_eq!(
        app.startup_pane_check(),
        Ok(false),
        "a missing visible runtime cannot qualify"
    );
}

#[test]
fn exact_retained_saved_text_is_data_after_scope_admission_not_a_hosted_waiver() {
    if isolated("exact_retained_saved_text_is_data_after_scope_admission_not_a_hosted_waiver") {
        return;
    }
    let daemon = ScriptedDaemon::start();
    let (mut app, active, hidden, pane, identity) = cached_chat();
    let CardKind::Chat(source) = &pane.kind else {
        unreachable!()
    };
    let source = source.clone();
    let durable = Arc::make_mut(&mut app.durable);
    durable.local_only_cards.insert(pane.id);
    durable
        .pending_chat_admissions
        .insert(pane.id, source.clone());
    app.shared_views = State::for_workspace(&app.durable);
    app.chat_ui =
        chat_ui::State::with_drafts(HashMap::from([(pane.id, "Saved data only  ".into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert_eq!(app.startup_pane_check(), Ok(false));
    let mut view = View::empty(hidden);
    view.retired.push(pane.id);
    admit(
        &mut app,
        active,
        hidden,
        model(identity, active, hidden, view),
    );
    assert!(daemon.requests().is_empty());
    assert_eq!(app.startup_pane_check(), Ok(true));
    let saved = app.persistent_workspace();
    assert_eq!(saved.pending_chat_admissions.get(&pane.id), Some(&source));
    assert_eq!(
        saved.chat_drafts.get(&pane.id).map(String::as_str),
        Some("Saved data only  ")
    );
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Chat(source.clone())
    );
    assert!(visible_text(&app, pane.id).contains("Saved data only  "));
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    assert_eq!(app.startup_pane_check(), Ok(true));
    Arc::make_mut(&mut app.durable)
        .local_only_cards
        .remove(&pane.id);
    assert!(
        app.startup_pane_check().is_err(),
        "a pending marker alone cannot waive a hosted pane"
    );
    let durable = Arc::make_mut(&mut app.durable);
    durable.local_only_cards.insert(pane.id);
    let mut wrong = source;
    wrong.launch.session_id = Some("another-source".into());
    durable.pending_chat_admissions.insert(pane.id, wrong);
    assert!(
        app.startup_pane_check().is_err(),
        "another source's marker cannot waive readiness"
    );
    assert!(daemon.requests().is_empty());
}

/// When a pane goes whose conversation is being found again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retired {
    /// Its start still stands in the line.
    BeforeItsTurn,
    /// The daemon has answered, and the window has yet to hear it.
    BeforeReady,
}

fn exercise_canonical_upgrade(refuse_lineage: bool, retired: Option<Retired>) {
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let CardKind::Chat(source) = &pane.kind else {
        unreachable!()
    };
    let source = source.clone();
    let mut canonical = source.clone();
    canonical.proof = Some(HostSessionProof {
        host_session_id: "live-host".into(),
        boot_id: "boot".into(),
        host_incarnation: "live-incarnation".into(),
    });
    let daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: source.clone(),
        canonical: canonical.clone(),
        refuse_lineage,
        attachable: Vec::new(),
    }));
    let text = "Draft stays here  ";
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, text.into())]));
    let disk = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        disk.path().join("upgrade.sqlite"),
        crate::model::BootId::new("boot"),
    )
    .unwrap();
    app.session = Some(writer);
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let (target, allocation) = match app.cards.get(&pane.id).unwrap() {
        CardRuntime::Chat(runtime) => (
            runtime.target,
            &**runtime as *const chat_ui::Runtime as usize,
        ),
        _ => panic!("saved source must have inert Content"),
    };
    let cursor = app.handle_chat_ui(chat_ui::Action::ComposerCursor(
        target,
        cosmic::iced::widget::text_editor::Cursor {
            position: cosmic::iced::widget::text_editor::Position { line: 0, column: 6 },
            selection: None,
        },
    ));
    settle(&mut app, cursor);
    pane.kind = CardKind::Chat(canonical.clone());
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    let authoritative = model(identity, active, hidden, view);
    let (tx, requests) = test_model_channel();
    app.workspace_model_tx = tx;
    let connected = app.apply_workspace_model_update(test_server::connected(authoritative.clone()));
    settle(&mut app, connected);
    let mut seeds = queued_seed_requests(&requests);
    if let Some(request) = seeds.remove(&Scope::Channel(active)) {
        let receipt = seeded_view(request, &authoritative, &authoritative);
        let first = app.apply_workspace_model_update(receipt);
        settle(&mut app, first);
    }
    let hidden_scope = Scope::Channel(hidden);
    let request = seeds
        .remove(&hidden_scope)
        .expect("restoring unmatched ownership needs a seed receipt");
    let receipt = seeded_view(request, &authoritative, &authoritative);
    let admission = app.apply_workspace_model_update(receipt);
    if !refuse_lineage && retired.is_none() {
        let before = app.persistent_workspace();
        assert_eq!(
            before
                .cards
                .iter()
                .find(|card| card.id == pane.id)
                .unwrap()
                .kind,
            CardKind::Chat(source.clone()),
            "projection cannot snapshot canonical ownership before lineage and writer receipt"
        );
        assert_eq!(
            before.chat_drafts.get(&pane.id).map(String::as_str),
            Some(text)
        );
    }
    let retire = |app: &mut Cagents| {
        let before = app.workspace_model.clone();
        let mut newer = before.clone();
        let view = newer
            .views
            .iter_mut()
            .find(|view| view.scope == hidden_scope)
            .unwrap();
        let change = Change::Remove { id: pane.id };
        let edit = change_view(
            hidden_scope.clone(),
            view.revision,
            uuid::Uuid::new_v4(),
            change.clone(),
        );
        assert!(view.apply(&change).unwrap());
        let scopes = std::slice::from_ref(&hidden_scope);
        advance_views(&mut newer, scopes);
        let update = observe_views(&before, &newer, edit, view_effects(&before, &newer, scopes));
        let projection = app.apply_workspace_model_update(update);
        settle(app, projection);
        assert!(!app.chat_start_pending(pane.id));
        assert!(!app.card_state(pane.id).unwrap().existence.is_open());
    };
    if retired == Some(Retired::BeforeItsTurn) {
        retire(&mut app);
    }
    let mut ready_seen = false;
    let mut receipt_seen = false;
    let mut late = None;
    settle_observing(&mut app, admission, |app, message| {
        if matches!(&message, Message::ChatUi(chat_ui::Action::Ready(..))) && !ready_seen {
            ready_seen = true;
            if retired == Some(Retired::BeforeReady) {
                late = Some(message);
                return None;
            }
            if !refuse_lineage && retired.is_none() {
                assert_eq!(
                    app.persistent_workspace()
                        .cards
                        .iter()
                        .find(|card| card.id == pane.id)
                        .unwrap()
                        .kind,
                    CardKind::Chat(source.clone())
                );
            }
        }
        if let Message::ChatUi(chat_ui::Action::UpgradeCommitted(_, _, result)) = &message {
            assert!(
                result.is_ok(),
                "actual session writer must acknowledge: {result:?}"
            );
            receipt_seen = true;
        }
        Some(message)
    });
    if let Some(late) = late {
        retire(&mut app);
        settle_observing(&mut app, cosmic::task::message(late), |_, message| {
            receipt_seen |= matches!(
                &message,
                Message::ChatUi(chat_ui::Action::UpgradeCommitted(..))
            );
            Some(message)
        });
    }
    assert!(ready_seen);
    if retired == Some(Retired::BeforeItsTurn) {
        assert!(
            daemon.resolutions().is_empty() && daemon.requests().is_empty(),
            "nobody waits for a conversation whose pane went before its turn"
        );
    } else {
        assert_eq!(daemon.resolutions(), vec![source.clone()]);
        assert_eq!(
            daemon.requests(),
            if refuse_lineage {
                Vec::new()
            } else {
                vec![canonical.clone()]
            },
            "refused lineage cannot fall back to provider activation"
        );
    }
    assert!(!app.chat_start_pending(pane.id));
    let saved = app.persistent_workspace();
    if retired.is_some() {
        assert!(
            !receipt_seen,
            "a stale Ready cannot authorize a writer rebind"
        );
        let copy = *saved
            .chat_drafts
            .iter()
            .find(|(_, draft)| draft.as_str() == text)
            .unwrap()
            .0;
        assert_ne!(copy, pane.id);
        assert!(app.chat_awaiting_admission(copy));
        assert_eq!(
            app.card_state(copy).unwrap().kind,
            CardKind::Chat(source.clone())
        );
        let CardRuntime::Chat(runtime) = app.cards.get(&copy).unwrap() else {
            unreachable!()
        };
        assert_eq!(
            &**runtime as *const chat_ui::Runtime as usize, allocation,
            "retirement must move the full original Content owner before the late Ready"
        );
        assert_eq!(saved.pending_chat_admissions.get(&copy), Some(&source));
        assert_eq!(app.startup_pane_check(), Ok(true));
        app.persist();
        app.session
            .as_ref()
            .unwrap()
            .flush(Duration::from_secs(5))
            .unwrap();
        let loaded = app
            .session
            .as_ref()
            .unwrap()
            .operation_store()
            .load_workspace(saved.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded
                .cards
                .iter()
                .find(|card| card.id == copy)
                .unwrap()
                .kind,
            CardKind::Chat(source.clone())
        );
        assert_eq!(loaded.pending_chat_admissions.get(&copy), Some(&source));
        assert_eq!(
            loaded.chat_drafts.get(&copy).map(String::as_str),
            Some(text)
        );
        assert!(
            !loaded
                .cards
                .iter()
                .find(|card| card.id == pane.id)
                .unwrap()
                .existence
                .is_open()
        );
        return;
    }
    if refuse_lineage {
        assert!(
            !receipt_seen,
            "refused lineage cannot receive a writer rebind receipt"
        );
        // Only the proof changed, so this is still the pane's conversation:
        // its draft stays on it, and no copy is kept beside it.
        assert_eq!(
            saved
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .count(),
            1
        );
        assert_eq!(
            saved.chat_drafts.get(&pane.id).map(String::as_str),
            Some(text)
        );
        assert!(saved.pending_chat_admissions.is_empty());
        assert!(matches!(
            app.cards.get(&pane.id),
            Some(CardRuntime::Failed(_))
        ));
        assert_eq!(
            app.startup_pane_check(),
            Ok(true),
            "offscreen failure does not block ready"
        );
        Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
        assert!(
            app.startup_pane_check().is_err(),
            "required visible canonical recovery remains incomplete"
        );
    } else {
        assert!(
            receipt_seen,
            "strict wire proof must pass through the actual durable receipt"
        );
        assert_eq!(
            saved
                .cards
                .iter()
                .filter(|card| card.existence.is_open())
                .count(),
            1
        );
        assert_eq!(
            saved.chat_drafts.get(&pane.id).map(String::as_str),
            Some(text)
        );
        assert!(saved.pending_chat_admissions.is_empty());
        let runtime = match app.cards.get(&pane.id).unwrap() {
            CardRuntime::Chat(runtime) => runtime,
            _ => panic!("canonical chat must be attached"),
        };
        assert_eq!(
            &**runtime as *const chat_ui::Runtime as usize, allocation,
            "retain the original Content owner"
        );
        let target = runtime.target;
        let edit = app.handle_chat_ui(chat_ui::Action::Composer(
            target,
            cosmic::iced::widget::text_editor::Action::Edit(
                cosmic::iced::widget::text_editor::Edit::Paste(Arc::new("X".into())),
            ),
        ));
        settle(&mut app, edit);
        assert_eq!(
            app.persistent_workspace()
                .chat_drafts
                .get(&pane.id)
                .map(String::as_str),
            Some("Draft Xstays here  "),
            "an actual editor edit must use the pre-upgrade caret"
        );
    }
    if !refuse_lineage {
        assert_eq!(app.startup_pane_check(), Ok(true));
    }
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let stored = app
        .session
        .as_ref()
        .unwrap()
        .operation_store()
        .load_card(pane.id, None)
        .unwrap()
        .unwrap();
    assert_eq!(stored.kind, CardKind::Chat(canonical));
    if refuse_lineage {
        let loaded = app
            .session
            .as_ref()
            .unwrap()
            .operation_store()
            .load_workspace(saved.id, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            loaded.chat_drafts.get(&pane.id).map(String::as_str),
            Some(text)
        );
        assert!(loaded.pending_chat_admissions.is_empty());
    }
    assert!(app.card_state(pane.id).unwrap().existence.is_open());
}

#[derive(PartialEq, Eq)]
enum ReopeningAttachment {
    ReportedTitle,
    Succeeds,
    RegistryChanges,
    Retry,
    ObserverUnverified,
    Moved,
    Closed,
    Replaced,
    MissingMarker,
    Deadline,
    RefusedWrite,
    ReopenAfterRefusal,
    BusyWrite,
    RepeatedBusyWrite,
    DisconnectedAtReceipt,
    PredecessorAtReceipt,
    QueueBeforeReady,
    QueueAfterReady,
    QueueAfterRevocation,
}

fn reopening_completed_queue(target: chat_ui::Target, canonical: &Session) -> chat_ui::Action {
    chat_ui::Action::Wake(
        target,
        crate::chat::client::Wake::CompletedQueue {
            source: Box::new(canonical.clone()),
            messages: vec![crate::chat::QueuedMessage {
                id: "confirmed-queued".into(),
                text: "A recovered message".into(),
                editable: true,
                delivery: Default::default(),
                attachments: vec![],
            }],
            current: true,
        },
    )
}

fn exercise_reopening_attachment(scenario: ReopeningAttachment) {
    let (mut app, active, hidden, mut pane, identity) = cached_chat();
    let CardKind::Chat(source) = &mut pane.kind else {
        unreachable!()
    };
    source.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    let source = source.clone();
    let mut canonical = source.clone();
    let proof = scripted_proof();
    canonical.proof = Some(proof.clone());
    let daemon = ScriptedDaemon::with_workspace(
        Some(UpgradeScript {
            source: source.clone(),
            canonical: canonical.clone(),
            refuse_lineage: false,
            attachable: Vec::new(),
        }),
        scenario == ReopeningAttachment::Retry,
        true,
    );
    let text = "Continue in the same conversation";
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(pane.id, text.into())]));
    let queued = "A message previously queued on the old daemon";
    let had_waiting = matches!(
        scenario,
        ReopeningAttachment::Retry | ReopeningAttachment::DisconnectedAtReceipt
    );
    if had_waiting {
        app.chat_ui = std::mem::take(&mut app.chat_ui).with_waiting_messages(HashMap::from([(
            pane.id,
            crate::model::SavedQueue {
                host: source.proof.clone(),
                messages: vec![crate::chat::QueuedMessage {
                    id: "saved-waiting".into(),
                    text: queued.into(),
                    editable: true,
                    delivery: Default::default(),
                    attachments: vec![],
                }],
                ..Default::default()
            },
        )]));
    }
    app.card_state_mut(pane.id).unwrap().kind = CardKind::Chat(source.clone());
    Arc::make_mut(&mut app.durable).active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.startup_gate.initial_panes.capture(
        crate::instance::WindowRestorePolicy::ExistingOnly,
        app.durable.cards.iter(),
    );
    let disk = tempfile::tempdir().unwrap();
    let database = disk.path().join("reopening.sqlite");
    let boot = crate::model::BootId::new("boot");
    let (writer, _) = crate::session::SessionRuntime::open(&database, boot.clone()).unwrap();
    app.session = Some(writer);
    app.persist();
    app.session
        .as_ref()
        .unwrap()
        .flush(Duration::from_secs(5))
        .unwrap();
    let startup = app.initialize_runtimes();
    settle_at(&mut app, "initialize saved pane", startup);
    assert!(app.chat_awaiting_admission(pane.id));

    // Presentation differs from the last committed view. This still needs a
    // SeedView, although the exact chat's identity and placement agree.
    pane.title = "The committed title".into();
    let mut view = View::empty(hidden);
    view.panes.push(pane.clone());
    let mut shared = model(identity, active, hidden, view);
    // A completed transfer retires the old membership only. The one pane
    // matching the saved destination remains the exact owner.
    shared
        .views
        .iter_mut()
        .find(|view| view.scope == Scope::Channel(active))
        .expect("former view")
        .retired
        .push(pane.id);
    let scope = Scope::Channel(hidden);
    let (tx, requests) = test_model_channel();
    app.workspace_model_tx = tx;
    let connected = app.apply_workspace_model_update(ModelUpdate::ConnectedReopening {
        model: shared.clone(),
        closed: vec![],
        proof: proof.clone(),
    });
    let mut changed = false;
    settle_observing_at(
        &mut app,
        "attach while the writer is held",
        connected,
        |app, message| {
            if scenario == ReopeningAttachment::QueueBeforeReady
                && let Message::ChatUi(chat_ui::Action::ReopeningReady(target, ..)) = &message
            {
                drop(app.handle_chat_ui(reopening_completed_queue(*target, &canonical)));
            }
            if scenario == ReopeningAttachment::RegistryChanges
                && !changed
                && matches!(
                    &message,
                    Message::ChatUi(chat_ui::Action::ReopeningReady(..))
                )
            {
                changed = true;
                let mut foreign = shared.clone();
                foreign.identity = uuid::Uuid::new_v4();
                let task = app.apply_workspace_model_update(ModelUpdate::ConnectedReopening {
                    model: foreign,
                    closed: vec![],
                    proof: proof.clone(),
                });
                drop(task);
            }
            Some(message)
        },
    );
    assert!(!app.shared_views.initialized.contains(&scope));
    assert!(queued_seed_requests(&requests).is_empty());
    assert_eq!(
        app.durable.pending_chat_admissions.get(&pane.id),
        Some(&source)
    );
    assert_eq!(daemon.resolutions(), vec![source.clone(), source.clone()]);
    assert_eq!(daemon.requests(), vec![canonical.clone()]);
    if scenario == ReopeningAttachment::Retry {
        assert!(app.chat_awaiting_admission(pane.id));
        assert!(app.reopening_chat_retry(pane.id).is_some());
        assert!(daemon.commands.lock().unwrap().is_empty());
        daemon.refuse_attachment.store(false, Ordering::Release);
        let retry = app.retry_card(pane.id);
        assert!(
            app.reopening_chat_retry(pane.id).is_none(),
            "only one attach attempt at a time"
        );
        settle_at(&mut app, "retry the retained reader", retry);
        assert_eq!(daemon.resolutions(), vec![source.clone(); 4]);
        assert_eq!(daemon.requests(), vec![canonical.clone(); 2]);
    }

    let (ready, target) = match app.cards.get(&pane.id).unwrap() {
        CardRuntime::Chat(runtime) => (runtime.startup_host_proof(), runtime.target),
        _ => panic!("saved chat missing"),
    };
    if scenario == ReopeningAttachment::RegistryChanges {
        assert!(changed);
        assert!(ready.is_none());
        assert!(app.chat_awaiting_admission(pane.id));
        assert_eq!(
            app.card_state(pane.id).unwrap().kind,
            CardKind::Chat(source)
        );
        assert!(daemon.commands.lock().unwrap().is_empty());
        return;
    }

    assert_eq!(ready, Some(proof.clone()));
    assert!(!app.chat_awaiting_admission(pane.id));
    if matches!(
        scenario,
        ReopeningAttachment::QueueBeforeReady
            | ReopeningAttachment::QueueAfterReady
            | ReopeningAttachment::QueueAfterRevocation
    ) {
        if scenario == ReopeningAttachment::QueueAfterReady {
            drop(app.handle_chat_ui(reopening_completed_queue(target, &canonical)));
        }
        let expected = format!("A recovered message\n{text}");
        drop(app.apply_workspace_model_update(ModelUpdate::Unavailable(
            "Observer disconnected".into(),
        )));
        assert!(!app.chat_has_reopening_attachment(pane.id));
        if scenario == ReopeningAttachment::QueueAfterRevocation {
            drop(app.handle_chat_ui(reopening_completed_queue(target, &canonical)));
        }
        assert_eq!(
            app.chat_composer_text(pane.id).as_deref(),
            Some(expected.as_str())
        );
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts.get(&pane.id), Some(&expected));
        assert!(saved.returned_chat_queues.contains_key(&pane.id));
        assert!(daemon.commands.lock().unwrap().is_empty());
        return;
    }
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Chat(source.clone())
    );
    let sent = app.handle_chat_ui(chat_ui::Action::Submit(
        target,
        crate::chat::PromptMode::Send,
    ));
    let mut accepted = false;
    settle_observing_at(
        &mut app,
        "send on the retained reader",
        sent,
        |app, message| {
            if let Message::ChatUi(chat_ui::Action::CommandFinished(received, _, result)) = &message
            {
                assert_eq!(*received, target);
                assert!(result.is_ok(), "fixture prompt was refused: {result:?}");
                accepted = true;
                let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
                    panic!("retained chat missing");
                };
                let handle = runtime.handle().unwrap();
                // The scripted daemon accepts the IPC command without running a
                // provider. Publish its completed turn before reducing the ACK,
                // so the app needn't wait five seconds for the turn watchdog.
                let mut snapshot = (*handle.snapshot()).clone();
                snapshot.generation += 1;
                snapshot.turn_generation += 1;
                handle.replace_snapshot_for_test(snapshot);
            }
            Some(message)
        },
    );
    assert!(accepted, "the window must process the send acknowledgment");
    assert!(daemon.commands.lock().unwrap().iter().any(|(id, command)| {
        *id == canonical.id
            && matches!(command, crate::chat::Command::Prompt { text: submitted, .. } if submitted == text)
    }));
    assert!(queued_seed_requests(&requests).is_empty());
    assert_eq!(
        app.durable.pending_chat_admissions.get(&pane.id),
        Some(&source)
    );
    app.persist();
    let mut writer = app.session.take().unwrap();
    writer.flush(Duration::from_secs(5)).unwrap();
    writer.shutdown();
    drop(writer);
    let (writer, restored) = crate::session::SessionRuntime::open(&database, boot).unwrap();
    let restored = restored.unwrap();
    assert_eq!(
        restored.pending_chat_admissions.get(&pane.id),
        Some(&source)
    );
    assert!(
        restored
            .cards
            .iter()
            .any(|card| { card.id == pane.id && card.kind == CardKind::Chat(source.clone()) })
    );

    let live = match app.cards.get(&pane.id).unwrap() {
        CardRuntime::Chat(runtime) => Arc::clone(runtime.handle().unwrap()),
        _ => panic!("retained chat missing"),
    };
    let assert_same_attachment = |app: &Cagents| {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
            panic!("retained chat missing");
        };
        assert_eq!(runtime.target, target);
        assert!(Arc::ptr_eq(runtime.handle().unwrap(), &live));
        assert_eq!(app.composer_send_refusal(target), None);
    };
    let assert_attachment_lost = |app: &Cagents| {
        assert!(!app.chat_has_reopening_attachment(pane.id));
        assert!(
            !matches!(app.cards.get(&pane.id), Some(CardRuntime::Chat(runtime))
            if runtime.handle().is_some_and(|handle| Arc::ptr_eq(handle, &live)))
        );
    };
    let assert_admitted_reader = |app: &Cagents, expected: &Session| {
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
            panic!("admitted chat missing");
        };
        let handle = runtime.handle().expect("the admitted reader is live");
        assert!(handle.is_connected());
        assert_eq!(handle.session(), *expected);
    };
    app.session = Some(writer);
    let mut writable = shared;
    writable.sequence += 1;
    let connected = app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
        model: writable.clone(),
        closed: vec![],
        proof: Some(proof.clone()),
    });
    settle_at(
        &mut app,
        "observe the writer with the predecessor still listed",
        connected,
    );
    assert!(app.chat_has_reopening_attachment(pane.id));
    assert_same_attachment(&app);
    assert_eq!(
        app.durable.pending_chat_admissions.get(&pane.id),
        Some(&source)
    );

    if scenario == ReopeningAttachment::MissingMarker {
        Arc::make_mut(&mut app.durable)
            .pending_chat_admissions
            .remove(&pane.id);
        drop(app.apply_workspace_model_update(ModelUpdate::Unavailable(
            "Observer disconnected".into(),
        )));
        assert_attachment_lost(&app);
        return;
    }

    if matches!(
        scenario,
        ReopeningAttachment::ObserverUnverified
            | ReopeningAttachment::Moved
            | ReopeningAttachment::Replaced
    ) {
        let mut changed = writable.clone();
        changed.sequence += 1;
        let update = match scenario {
            ReopeningAttachment::ObserverUnverified => {
                ModelUpdate::Unavailable("Observer disconnected".into())
            }
            ReopeningAttachment::Moved => {
                crate::workspace_model::views::transfer(
                    &mut changed.views,
                    &scope,
                    pane.id,
                    &Scope::Channel(active),
                    None,
                )
                .unwrap();
                ModelUpdate::Read(changed)
            }
            ReopeningAttachment::Replaced => {
                let mut replacement = canonical.clone();
                replacement.launch.session_id = Some("other-conversation".into());
                changed
                    .views
                    .iter_mut()
                    .find(|view| view.scope == scope)
                    .unwrap()
                    .panes[0]
                    .kind = CardKind::Chat(replacement);
                ModelUpdate::Read(changed)
            }
            _ => unreachable!(),
        };
        let projection = app.apply_workspace_model_update(update);
        assert_attachment_lost(&app);
        // A subsequent ordinary attachment, if the new view permits it,
        // belongs to that view. The old live reader is revoked immediately.
        drop(projection);
        return;
    }

    let seed = queued_seed_requests(&requests)
        .remove(&scope)
        .expect("migration can begin once the writer returns");
    let admission = app.apply_workspace_model_update(seeded_view(seed, &writable, &writable));
    settle_at(&mut app, "admit the scope", admission);
    assert!(app.shared_views.initialized.contains(&scope));
    assert_same_attachment(&app);
    assert_eq!(
        app.durable.pending_chat_admissions.get(&pane.id),
        Some(&source)
    );

    if scenario == ReopeningAttachment::Deadline {
        let deadline = app.reopening_chat_deadline().unwrap();
        writable.sequence += 1;
        let repeated = app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model: writable,
            closed: vec![],
            proof: Some(proof.clone()),
        });
        settle_at(&mut app, "observe another predecessor snapshot", repeated);
        assert_eq!(app.reopening_chat_deadline(), Some(deadline));
        let early = app.handle_chat_ui(chat_ui::Action::ReopeningExpired(
            deadline - Duration::from_millis(1),
        ));
        settle_at(&mut app, "ignore a superseded deadline", early);
        assert_same_attachment(&app);
        let expired = app.handle_chat_ui(chat_ui::Action::ReopeningExpired(deadline));
        assert_attachment_lost(&app);
        settle_at(&mut app, "readmit after the deadline", expired);
        assert!(!app.chat_awaiting_admission(pane.id));
        assert!(!app.durable.pending_chat_admissions.contains_key(&pane.id));
        assert_eq!(
            app.card_state(pane.id).unwrap().kind,
            CardKind::Chat(canonical.clone())
        );
        assert_admitted_reader(&app, &canonical);
        assert_eq!(daemon.requests(), vec![canonical; 2]);
        return;
    }

    let draft = "A second message still being edited";
    let edit = app.handle_chat_ui(chat_ui::Action::Composer(
        target,
        cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Paste(Arc::new(draft.into())),
        ),
    ));
    settle_at(&mut app, "edit the unsent draft", edit);
    assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(draft));

    let mut upgraded = writable.clone();
    let view = upgraded
        .views
        .iter_mut()
        .find(|view| view.scope == scope)
        .expect("retained pane's committed view");
    let mut successor = pane.clone();
    successor.kind = CardKind::Chat(canonical.clone());
    let change = Change::Update {
        before: pane.clone(),
        pane: successor,
    };
    let edit = change_view(
        scope.clone(),
        view.revision,
        uuid::Uuid::new_v4(),
        change.clone(),
    );
    assert!(view.apply(&change).unwrap());
    let scopes = std::slice::from_ref(&scope);
    advance_views(&mut upgraded, scopes);
    let update = observe_views(
        &writable,
        &upgraded,
        edit,
        view_effects(&writable, &upgraded, scopes),
    );
    let write_refused = matches!(
        scenario,
        ReopeningAttachment::RefusedWrite | ReopeningAttachment::ReopenAfterRefusal
    );
    let writer = if write_refused {
        app.session.take()
    } else {
        None
    };
    let reported = "A title reported since";
    if scenario == ReopeningAttachment::ReportedTitle {
        app.card_state_mut(pane.id).unwrap().title = reported.into();
        app.reported_title_save.cards.insert(pane.id);
        drop(app.save_navigation_soon());
    }
    let checkpoint = app.apply_workspace_model_update(update);
    assert!(app.chat_has_reopening_attachment(pane.id));
    assert_same_attachment(&app);
    if scenario == ReopeningAttachment::ReportedTitle {
        assert_eq!(app.card_state(pane.id).unwrap().title, reported);
        return;
    }
    let saved = app.persistent_workspace();
    assert_eq!(
        saved
            .cards
            .iter()
            .find(|card| card.id == pane.id)
            .unwrap()
            .kind,
        CardKind::Chat(source.clone()),
        "ordinary saves keep the predecessor until the writer acknowledges the rebind"
    );
    assert_eq!(saved.pending_chat_admissions.get(&pane.id), Some(&source));
    let mut receipts = 0;
    settle_observing_at(
        &mut app,
        "settle the successor write",
        checkpoint,
        |app, message| {
            if let Message::ChatUi(chat_ui::Action::ReopeningCommitted(received, result)) = &message
            {
                assert_eq!(*received, target);
                assert_same_attachment(app);
                receipts += 1;
                if write_refused {
                    assert!(matches!(
                        result,
                        Err(crate::session::ChatRebindError::Failed(_))
                    ));
                    return Some(message);
                }
                assert!(result.is_ok(), "writer rebind failed: {result:?}");
                if scenario == ReopeningAttachment::BusyWrite && receipts == 1
                    || scenario == ReopeningAttachment::RepeatedBusyWrite
                {
                    // Deliver a typed failure at the receipt boundary. A second
                    // write to this same row is idempotent in the real store.
                    return Some(Message::ChatUi(chat_ui::Action::ReopeningCommitted(
                        target,
                        Err(crate::session::ChatRebindError::Busy("fixture busy".into())),
                    )));
                }
                if scenario == ReopeningAttachment::DisconnectedAtReceipt {
                    live.disconnect_for_test();
                }
                if scenario == ReopeningAttachment::PredecessorAtReceipt {
                    let mut predecessor = writable.clone();
                    predecessor.sequence = upgraded.sequence + 1;
                    drop(
                        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                            model: predecessor,
                            closed: vec![],
                            proof: Some(proof.clone()),
                        }),
                    );
                    assert_attachment_lost(app);
                }
                if scenario == ReopeningAttachment::Closed {
                    let mut closed = upgraded.clone();
                    closed.sequence += 1;
                    drop(
                        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                            model: closed,
                            closed: vec![pane.id],
                            proof: Some(proof.clone()),
                        }),
                    );
                    assert_attachment_lost(app);
                }
            }
            Some(message)
        },
    );
    let retried = matches!(
        scenario,
        ReopeningAttachment::BusyWrite | ReopeningAttachment::RepeatedBusyWrite
    );
    assert_eq!(receipts, if retried { 2 } else { 1 });
    if scenario == ReopeningAttachment::Closed {
        assert_attachment_lost(&app);
        return;
    }
    if write_refused || scenario == ReopeningAttachment::RepeatedBusyWrite {
        let mut repeated = upgraded.clone();
        repeated.sequence += 1;
        let snapshot = app.apply_workspace_model_update(ModelUpdate::Read(repeated));
        settle_at(
            &mut app,
            "observe a snapshot after a writer refusal",
            snapshot,
        );
        assert_attachment_lost(&app);
        assert!(app.chat_awaiting_admission(pane.id));
        assert_eq!(
            app.card_state(pane.id).unwrap().kind,
            CardKind::Chat(source.clone())
        );
        assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(draft));
        assert_eq!(daemon.requests(), vec![canonical.clone()]);
        let visible = element_text(app.card_view(pane.id, true, false));
        assert!(
            visible.contains("Try again") && visible.contains("Saved draft"),
            "{visible}"
        );
        let name = app.notice_pane_name(pane.id).unwrap();
        assert!(app.notices.entries.iter().any(|entry| {
            entry.notice.key == Some(crate::app::NoticeKey::ChatAttach(pane.id))
                && entry.notice.message.contains(&name)
        }));
        if write_refused {
            app.session = writer;
            if scenario == ReopeningAttachment::RefusedWrite {
                let retry = app.update(Message::RetryCard(pane.id));
                settle_at(&mut app, "retry the failed writer handoff", retry);
            } else {
                writable.sequence = upgraded.sequence + 2;
                let reopening = app.apply_workspace_model_update(ModelUpdate::ConnectedReopening {
                    model: writable.clone(),
                    closed: vec![],
                    proof: proof.clone(),
                });
                settle_at(&mut app, "reattach after a second writer loss", reopening);
                let second_reader = match app.cards.get(&pane.id).unwrap() {
                    CardRuntime::Chat(runtime) => Arc::clone(runtime.handle().unwrap()),
                    _ => panic!("second retained reader missing"),
                };
                assert!(app.chat_has_reopening_attachment(pane.id));
                assert!(!Arc::ptr_eq(&live, &second_reader));
                writable.sequence += 1;
                let reopened = app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                    model: writable.clone(),
                    closed: vec![],
                    proof: Some(proof.clone()),
                });
                settle_at(&mut app, "observe the second writer return", reopened);
                assert!(app.chat_has_reopening_attachment(pane.id));
                upgraded.sequence = writable.sequence + 1;
                let successor = app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                    model: upgraded,
                    closed: vec![],
                    proof: Some(proof),
                });
                settle_at(&mut app, "settle the second writer handoff", successor);
                let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
                    panic!("second retained chat missing");
                };
                assert!(Arc::ptr_eq(runtime.handle().unwrap(), &second_reader));
            }
            assert_eq!(daemon.requests(), vec![canonical.clone(); 2]);
            assert!(!app.chat_has_reopening_attachment(pane.id));
            assert!(!app.durable.pending_chat_admissions.contains_key(&pane.id));
            assert_admitted_reader(&app, &canonical);
            assert_eq!(
                app.card_state(pane.id).unwrap().kind,
                CardKind::Chat(canonical)
            );
            assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(draft));
        }
        return;
    }
    if scenario == ReopeningAttachment::PredecessorAtReceipt {
        assert_attachment_lost(&app);
        assert!(app.chat_awaiting_admission(pane.id));
        assert_eq!(
            app.card_state(pane.id).unwrap().kind,
            CardKind::Chat(canonical.clone())
        );
        assert_eq!(daemon.requests(), vec![canonical.clone()]);
        upgraded.sequence += 2;
        let readmit = app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model: upgraded,
            closed: vec![],
            proof: Some(proof.clone()),
        });
        settle_at(&mut app, "readmit the saved successor", readmit);
    }
    if matches!(
        scenario,
        ReopeningAttachment::DisconnectedAtReceipt | ReopeningAttachment::PredecessorAtReceipt
    ) {
        assert_attachment_lost(&app);
    } else {
        assert_same_attachment(&app);
    }
    let expected_draft = if had_waiting {
        format!("{queued}\n{draft}")
    } else {
        draft.to_owned()
    };
    assert_eq!(
        app.chat_composer_text(pane.id),
        Some(expected_draft.clone())
    );
    assert!(!app.chat_has_reopening_attachment(pane.id));
    assert!(!app.durable.pending_chat_admissions.contains_key(&pane.id));
    assert!(
        !app.startup_gate
            .initial_panes
            .existing_only(pane.id, canonical.id)
    );
    assert_eq!(
        app.card_state(pane.id).unwrap().kind,
        CardKind::Chat(canonical.clone())
    );
    let attachments = if matches!(
        scenario,
        ReopeningAttachment::Retry
            | ReopeningAttachment::DisconnectedAtReceipt
            | ReopeningAttachment::PredecessorAtReceipt
    ) {
        2
    } else {
        1
    };
    assert_eq!(daemon.requests(), vec![canonical.clone(); attachments]);
    assert_eq!(
        daemon.resolutions(),
        vec![
            source;
            if scenario == ReopeningAttachment::Retry {
                4
            } else {
                2
            }
        ]
    );
    assert_eq!(
        daemon.commands.lock().unwrap().len(),
        1,
        "migration must not resend"
    );
    match app.cards.get(&pane.id).unwrap() {
        CardRuntime::Chat(runtime) => assert_eq!(runtime.startup_host_proof(), Some(proof)),
        _ => panic!("canonical chat missing"),
    }
    let mut writer = app.session.take().unwrap();
    writer.flush(Duration::from_secs(5)).unwrap();
    writer.shutdown();
    drop(writer);
    let (_, restored) =
        crate::session::SessionRuntime::open(&database, crate::model::BootId::new("boot")).unwrap();
    let restored = restored.unwrap();
    assert!(!restored.pending_chat_admissions.contains_key(&pane.id));
    assert!(
        restored
            .cards
            .iter()
            .any(|card| { card.id == pane.id && card.kind == CardKind::Chat(canonical.clone()) })
    );
    assert_eq!(
        restored.chat_drafts.get(&pane.id).map(String::as_str),
        Some(expected_draft.as_str())
    );
    assert!(!restored.chat_waiting_messages.contains_key(&pane.id));
}

#[test]
fn reopening_workspace_attaches_exact_retained_chat_and_leaves_migration_pending() {
    if isolated("reopening_workspace_attaches_exact_retained_chat_and_leaves_migration_pending") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Succeeds);
}

#[test]
fn reopening_workspace_rejects_late_attachment_after_registry_mismatch() {
    if isolated("reopening_workspace_rejects_late_attachment_after_registry_mismatch") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::RegistryChanges);
}

#[test]
fn reopening_workspace_retries_only_the_exact_retained_attachment() {
    if isolated("reopening_workspace_retries_only_the_exact_retained_attachment") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Retry);
}

/// The chat's new place is saved while the view that lists it is applied. That
/// must not save the rest of the window halfway, which takes a title reported
/// a moment ago as published, so the view's older one replaces it.
#[test]
fn reopening_chat_keeps_a_title_reported_before_its_successor_was_listed() {
    if isolated("reopening_chat_keeps_a_title_reported_before_its_successor_was_listed") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::ReportedTitle);
}

#[test]
fn reopening_chat_detaches_when_the_writable_observer_is_unverified() {
    if isolated("reopening_chat_detaches_when_the_writable_observer_is_unverified") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::ObserverUnverified);
}

#[test]
fn reopening_chat_detaches_when_the_writable_view_moves_its_pane() {
    if isolated("reopening_chat_detaches_when_the_writable_view_moves_its_pane") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Moved);
}

#[test]
fn reopening_chat_detaches_when_the_writable_view_replaces_its_conversation() {
    if isolated("reopening_chat_detaches_when_the_writable_view_replaces_its_conversation") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Replaced);
}

#[test]
fn reopening_chat_stays_detached_when_close_overtakes_the_writer_receipt() {
    if isolated("reopening_chat_stays_detached_when_close_overtakes_the_writer_receipt") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Closed);
}

#[test]
fn reopening_chat_revokes_reader_even_when_its_saved_marker_disappears() {
    if isolated("reopening_chat_revokes_reader_even_when_its_saved_marker_disappears") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::MissingMarker);
}

#[test]
fn reopening_chat_deadline_expires_when_the_view_never_advances() {
    if isolated("reopening_chat_deadline_expires_when_the_view_never_advances") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::Deadline);
}

#[test]
fn reopening_chat_returns_to_admission_on_permanent_write_failure() {
    if isolated("reopening_chat_returns_to_admission_on_permanent_write_failure") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::RefusedWrite);
}

#[test]
fn reopening_chat_can_keep_its_reader_through_a_second_writer_loss_after_a_refusal() {
    if isolated("reopening_chat_can_keep_its_reader_through_a_second_writer_loss_after_a_refusal") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::ReopenAfterRefusal);
}

#[test]
fn reopening_chat_retries_a_busy_write_without_replacing_the_reader() {
    if isolated("reopening_chat_retries_a_busy_write_without_replacing_the_reader") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::BusyWrite);
}

#[test]
fn reopening_chat_returns_to_admission_after_two_busy_writes() {
    if isolated("reopening_chat_returns_to_admission_after_two_busy_writes") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::RepeatedBusyWrite);
}

#[test]
fn reopening_chat_readmits_the_saved_successor_after_its_reader_disconnects() {
    if isolated("reopening_chat_readmits_the_saved_successor_after_its_reader_disconnects") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::DisconnectedAtReceipt);
}

#[test]
fn reopening_chat_keeps_the_saved_successor_when_a_predecessor_overtakes_its_receipt() {
    if isolated("reopening_chat_keeps_the_saved_successor_when_a_predecessor_overtakes_its_receipt")
    {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::PredecessorAtReceipt);
}

#[test]
fn reopening_chat_keeps_the_completed_queue_received_before_ready() {
    if isolated("reopening_chat_keeps_the_completed_queue_received_before_ready") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::QueueBeforeReady);
}

#[test]
fn reopening_chat_keeps_the_completed_queue_received_while_provisional() {
    if isolated("reopening_chat_keeps_the_completed_queue_received_while_provisional") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::QueueAfterReady);
}

#[test]
fn reopening_chat_keeps_the_completed_queue_delivered_just_after_revocation() {
    if isolated("reopening_chat_keeps_the_completed_queue_delivered_just_after_revocation") {
        return;
    }
    exercise_reopening_attachment(ReopeningAttachment::QueueAfterRevocation);
}

#[test]
fn canonical_upgrade_authenticates_lineage_and_preserves_original_content_through_writer_receipt() {
    if isolated(
        "canonical_upgrade_authenticates_lineage_and_preserves_original_content_through_writer_receipt",
    ) {
        return;
    }
    exercise_canonical_upgrade(false, None);
}

#[test]
fn refused_canonical_upgrade_keeps_the_draft_on_its_pane_without_provider_activation() {
    if isolated("refused_canonical_upgrade_keeps_the_draft_on_its_pane_without_provider_activation")
    {
        return;
    }
    exercise_canonical_upgrade(true, None);
}

#[test]
fn canonical_retirement_before_upgrade_ready_preserves_source_content_and_ignores_late_attachment()
{
    if isolated(
        "canonical_retirement_before_upgrade_ready_preserves_source_content_and_ignores_late_attachment",
    ) {
        return;
    }
    exercise_canonical_upgrade(false, Some(Retired::BeforeReady));
}

#[test]
fn canonical_retirement_before_an_upgrades_turn_preserves_source_content_and_asks_nothing() {
    if isolated(
        "canonical_retirement_before_an_upgrades_turn_preserves_source_content_and_asks_nothing",
    ) {
        return;
    }
    exercise_canonical_upgrade(false, Some(Retired::BeforeItsTurn));
}

#[test]
fn an_upgraded_visibility_reply_allows_peer_read_close_without_stopping_admission() {
    if isolated("an_upgraded_visibility_reply_allows_peer_read_close_without_stopping_admission") {
        return;
    }
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    fn exchange(
        stream: &mut UnixStream,
        proof: &HostSessionProof,
        request_id: u64,
        request: ClientRequest,
    ) -> ServerResponse {
        let connecting = matches!(&request, ClientRequest::Connect { .. });
        write_frame(
            stream,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: (!connecting).then(|| proof.clone()),
                request,
            },
        )
        .unwrap();
        let reply = read_frame::<ServerEnvelope>(stream).unwrap().unwrap();
        assert_eq!(reply.version, PROTOCOL_VERSION);
        assert_eq!(reply.request_id, Some(request_id));
        assert_eq!(&reply.proof, proof);
        match reply.message {
            ServerMessage::Response { response } => response,
            other => panic!("expected actual handshake reply: {other:?}"),
        }
    }

    let (_app, _, _, pane, _) = cached_chat();
    let CardKind::Chat(source) = pane.kind else {
        unreachable!()
    };
    let mut canonical = source.clone();
    let proof = HostSessionProof {
        host_session_id: "live-host".into(),
        boot_id: "boot".into(),
        host_incarnation: "live-incarnation".into(),
    };
    canonical.proof = Some(proof.clone());
    let daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: source.clone(),
        canonical: canonical.clone(),
        refuse_lineage: false,
        attachable: Vec::new(),
    }));
    // Darwin can still accept a peer write after a read-only shutdown.
    #[cfg(target_os = "linux")]
    let scenarios = [true, false];
    #[cfg(target_os = "macos")]
    let scenarios = [false];
    let mut cancellations = 0;
    for close_reader in scenarios {
        let mut stream =
            UnixStream::connect(crate::terminal_ipc::daemon_socket_path().unwrap()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        match exchange(
            &mut stream,
            &proof,
            1,
            ClientRequest::Connect {
                expected_host: None,
                resume: vec![],
            },
        ) {
            ServerResponse::Connected {
                proof: connected,
                resumed,
            } => {
                assert_eq!(connected, proof);
                assert!(resumed.is_empty());
            }
            other => panic!("Connect must succeed: {other:?}"),
        }
        match exchange(
            &mut stream,
            &proof,
            2,
            ClientRequest::ResolveUpgradeChat {
                source: source.clone(),
            },
        ) {
            ServerResponse::UpgradeChatResolved { session } => assert_eq!(session, canonical),
            other => panic!("exact lineage must succeed: {other:?}"),
        }
        match exchange(
            &mut stream,
            &proof,
            3,
            ClientRequest::ChatAttach {
                session: canonical.clone(),
            },
        ) {
            ServerResponse::ChatAttached { session, snapshot } => {
                assert_eq!(session, canonical);
                assert!(snapshot.ready);
                assert_eq!(snapshot.session_id, canonical.launch.session_id);
            }
            other => panic!("exact attachment must succeed: {other:?}"),
        }
        let visibility = ClientRequest::ChatVisibility {
            chat_id: canonical.id,
            visible: false,
        };
        if close_reader {
            // Keep the write half live so the real server receives the whole
            // request after its peer has already stopped accepting replies.
            stream.shutdown(Shutdown::Read).unwrap();
            cancellations += 1;
            write_frame(
                &mut stream,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: 4,
                    proof: Some(proof.clone()),
                    request: visibility,
                },
            )
            .unwrap();
            assert_eq!(
                daemon
                    .visibility_canceled
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap(),
                4
            );
        } else {
            assert!(matches!(
                exchange(&mut stream, &proof, 4, visibility),
                ServerResponse::Accepted
            ));
        }
        assert_eq!(
            daemon.visibility_cancellations.load(Ordering::Acquire),
            cancellations
        );
    }
    assert_eq!(daemon.resolutions(), vec![source; scenarios.len()]);
    assert_eq!(daemon.requests(), vec![canonical; scenarios.len()]);
    assert!(matches!(
        daemon.visibility_canceled.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    // Drop must join both actual server connections without masking a panic.
    drop(daemon);
}

/// `cached_chat`'s pane, here the channel's "lead", with a sibling pane in
/// the same channel whose saved descriptor is the one its agent runs now.
fn channel_with_sibling() -> (Cagents, ChannelId, ChannelId, Pane, Pane, uuid::Uuid) {
    let (mut app, active, hidden, lead, identity) = cached_chat();
    let mut sibling = lead.clone();
    sibling.id = CardId::new();
    sibling.title = "Sibling".into();
    let CardKind::Chat(session) = &mut sibling.kind else {
        unreachable!()
    };
    session.id = TerminalId::new();
    session.launch.session_id = Some("00000000-0000-4000-8000-000000000002".into());
    current_owner(&mut sibling);
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .iter_mut()
        .find(|c| c.id == hidden)
        .unwrap()
        .cards
        .push(sibling.id);
    durable.cards.push(CardState {
        id: sibling.id,
        generation: durable.generation,
        title: sibling.title.clone(),
        width_fraction: sibling.width_fraction,
        kind: sibling.kind.clone(),
        existence: Existence::Open,
    });
    durable.active_channel = Some(hidden);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views = State::for_workspace(&app.durable);
    (app, active, hidden, lead, sibling, identity)
}

fn chat_session(pane: &Pane) -> Session {
    match &pane.kind {
        CardKind::Chat(session) => session.clone(),
        _ => unreachable!(),
    }
}

fn open_cards(app: &Cagents) -> HashSet<CardId> {
    app.durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open())
        .map(|card| card.id)
        .collect()
}

/// A window opened on `saved` after saving and loading it through the real
/// store.
fn reload(saved: &crate::model::WorkspaceState) -> Cagents {
    let disk = tempfile::tempdir().unwrap();
    let store = crate::persistence::StateStore::open(
        disk.path().join("reloaded.sqlite"),
        crate::model::BootId::new("reloaded-startup"),
    )
    .unwrap();
    store
        .save_workspace(
            saved,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let loaded = store.load_workspace(saved.id, None).unwrap().unwrap();
    let (mut restored, _, _, _, _) = cached_chat();
    restored.chat_ui = chat_ui::State::for_workspace(&loaded);
    restored.durable = Arc::new(loaded);
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.shared_views = State::for_workspace(&restored.durable);
    restored.workspace_model = Default::default();
    restored
}

/// The occurrence recorded on #4115: after a reboot the daemon relaunched
/// the lead's conversation, so its descriptor changed only in its proof, and
/// the daemon had no upgrade lineage to prove. The pane's draft stays on the
/// pane, nothing is copied, and the channel's other pane is admitted, through
/// later reconciliations and a reload.
fn exercise_proof_only_relaunch(draft: &str) {
    let (mut app, active, hidden, mut lead, sibling, identity) = channel_with_sibling();
    let saved_lead = chat_session(&lead);
    let canonical_lead = current_owner(&mut lead);
    assert_eq!(canonical_lead.id, saved_lead.id);
    assert_eq!(
        canonical_lead.launch.session_id,
        saved_lead.launch.session_id
    );
    let daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: saved_lead,
        canonical: canonical_lead.clone(),
        refuse_lineage: true,
        attachable: vec![chat_session(&sibling)],
    }));
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([(lead.id, draft.into())]));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.panes.push(lead.clone());
    view.panes.push(sibling.clone());
    let mut model = model(identity, active, hidden, view);
    admit(&mut app, active, hidden, model.clone());
    let expected = HashSet::from([lead.id, sibling.id]);
    let check = |app: &mut Cagents| {
        assert!(
            app.shared_views.blocked.is_empty(),
            "the channel is admitted"
        );
        assert!(app.status.is_none(), "no notice: {:?}", app.status);
        assert_eq!(open_cards(app), expected, "no copy of the lead is kept");
        assert!(app.durable.pending_chat_admissions.is_empty());
        assert!(!app.chat_awaiting_admission(sibling.id));
        assert!(daemon.requests().contains(&chat_session(&sibling)));
        assert_eq!(
            app.persistent_workspace()
                .chat_drafts
                .get(&lead.id)
                .map(String::as_str),
            Some(draft),
            "the draft stays on its own pane"
        );
    };
    check(&mut app);
    // The unproved lineage still leaves reconnecting the lead explicit, and
    // says the draft comes back when it does.
    let Some(CardRuntime::Failed(notice)) = app.cards.get(&lead.id) else {
        panic!("the lead waits for Try again");
    };
    assert_eq!(
        notice.contains("your unsent draft comes back"),
        !draft.trim().is_empty(),
        "{}",
        notice.message()
    );
    for _ in 0..2 {
        model.sequence += 1;
        let read = app.apply_workspace_model_update(ModelUpdate::Read(model.clone()));
        settle(&mut app, read);
        check(&mut app);
    }
    let retry = app.update(Message::RetryCard(lead.id));
    settle(&mut app, retry);
    check(&mut app);
    assert!(
        daemon.requests().contains(&canonical_lead),
        "Try again attaches the daemon's descriptor"
    );
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&lead.id) else {
        panic!("Try again opens the lead");
    };
    assert_eq!(
        runtime.unsent_text(),
        draft,
        "the draft is back in its composer"
    );
    let mut restored = reload(&app.persistent_workspace());
    let startup = restored.initialize_runtimes();
    settle(&mut restored, startup);
    model.sequence = 1;
    admit(&mut restored, active, hidden, model);
    check(&mut restored);
    assert!(
        !restored.chat_awaiting_admission(lead.id),
        "reloaded, the lead attaches the daemon's descriptor"
    );
    assert!(daemon.requests().contains(&canonical_lead));
}

#[test]
fn proof_only_relaunch_keeps_a_whitespace_draft_without_a_copy() {
    if isolated("proof_only_relaunch_keeps_a_whitespace_draft_without_a_copy") {
        return;
    }
    exercise_proof_only_relaunch(" ");
}

#[test]
fn proof_only_relaunch_keeps_real_text_on_its_pane() {
    if isolated("proof_only_relaunch_keeps_real_text_on_its_pane") {
        return;
    }
    exercise_proof_only_relaunch("Check the leaderboard  ");
}

/// What becomes of a saved copy of the lead's draft, kept beside it before
/// #4115, once the window opens again.
#[derive(Clone, Copy)]
enum Healed {
    /// The copy goes, and the lead's draft is this.
    Retired(Option<&'static str>),
    /// The copy stays, closable, beside a lead with its own draft.
    Kept,
}

/// Saves a local copy of `lead` holding its `old` descriptor, after it in
/// channel `hidden`, as #4115 left one.
fn add_saved_copy(
    app: &mut Cagents,
    hidden: ChannelId,
    lead: &Pane,
    old: &crate::chat::Session,
) -> CardId {
    let copy = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(CardState {
        id: copy,
        generation: durable.generation,
        title: lead.title.clone(),
        width_fraction: lead.width_fraction,
        kind: CardKind::Chat(old.clone()),
        existence: Existence::Open,
    });
    let channel = durable
        .channels
        .iter_mut()
        .find(|c| c.id == hidden)
        .unwrap();
    let at = channel.cards.iter().position(|id| *id == lead.id).unwrap();
    channel.cards.insert(at + 1, copy);
    durable.local_only_cards.insert(copy);
    durable.pending_chat_admissions.insert(copy, old.clone());
    copy
}

/// A window saved with the state #4115 left: the lead attached to the
/// daemon's descriptor, and a local copy of its old descriptor and draft that
/// can never be admitted. Opening it again repairs the copy without holding
/// back the channel.
fn exercise_retained_copy(copy_draft: &'static str, lead_draft: &'static str, healed: Healed) {
    let (mut app, active, hidden, mut lead, sibling, identity) = channel_with_sibling();
    let old = chat_session(&lead);
    let canonical_lead = current_owner(&mut lead);
    app.card_state_mut(lead.id).unwrap().kind = lead.kind.clone();
    let copy = add_saved_copy(&mut app, hidden, &lead, &old);
    let mut drafts = HashMap::from([(copy, copy_draft.to_owned())]);
    if !lead_draft.is_empty() {
        drafts.insert(lead.id, lead_draft.to_owned());
    }
    app.chat_ui = chat_ui::State::with_drafts(drafts);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views = State::for_workspace(&app.durable);
    let mut app = reload(&app.persistent_workspace());
    assert!(app.is_retained_chat_copy(copy));
    let daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: canonical_lead.clone(),
        canonical: canonical_lead.clone(),
        refuse_lineage: false,
        attachable: vec![chat_session(&sibling)],
    }));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert!(app.chat_awaiting_admission(copy));
    let mut view = View::empty(hidden);
    view.panes.push(lead.clone());
    view.panes.push(sibling.clone());
    let mut model = model(identity, active, hidden, view);
    admit(&mut app, active, hidden, model.clone());
    let check = |app: &mut Cagents| {
        assert!(
            app.shared_views.blocked.is_empty(),
            "the channel is admitted"
        );
        assert!(app.status.is_none(), "no notice: {:?}", app.status);
        assert!(!app.chat_awaiting_admission(lead.id));
        assert!(!app.chat_awaiting_admission(sibling.id));
        let requests = daemon.requests();
        assert!(requests.contains(&canonical_lead));
        assert!(requests.contains(&chat_session(&sibling)));
        assert!(
            !app.waits_on_update_recovery(),
            "nothing waits on the daemon's restore"
        );
        let saved = app.persistent_workspace();
        match healed {
            Healed::Retired(lead_text) => {
                assert!(!app.card_state(copy).unwrap().existence.is_open());
                assert!(!app.workspace.order().any(|id| id == copy));
                assert!(
                    !saved
                        .channels
                        .iter()
                        .any(|channel| channel.cards.contains(&copy))
                );
                assert!(!saved.pending_chat_admissions.contains_key(&copy));
                assert!(!saved.local_only_cards.contains(&copy));
                assert!(!saved.chat_drafts.contains_key(&copy));
                assert_eq!(
                    saved.chat_drafts.get(&lead.id).map(String::as_str),
                    lead_text
                );
            }
            Healed::Kept => {
                assert!(app.card_state(copy).unwrap().existence.is_open());
                assert!(app.chat_awaiting_admission(copy));
                assert!(app.workspace.card(copy).is_some());
                let visible = visible_text(app, copy);
                assert!(
                    visible.contains(chat_ui::RETAINED_COPY_TITLE)
                        && visible.contains(copy_draft)
                        && visible.contains("Close copy"),
                    "{visible}"
                );
                assert_eq!(
                    saved.chat_drafts.get(&lead.id).map(String::as_str),
                    Some(lead_draft)
                );
                assert_eq!(
                    saved.chat_drafts.get(&copy).map(String::as_str),
                    Some(copy_draft)
                );
            }
        }
    };
    check(&mut app);
    model.sequence += 1;
    let read = app.apply_workspace_model_update(ModelUpdate::Read(model));
    settle(&mut app, read);
    check(&mut app);
    if matches!(healed, Healed::Kept) {
        let attached = daemon.requests().len();
        let close = app.update(Message::CloseCard(copy));
        settle(&mut app, close);
        assert!(!app.card_state(copy).unwrap().existence.is_open());
        assert!(!app.durable.pending_chat_admissions.contains_key(&copy));
        assert_eq!(
            daemon.requests().len(),
            attached,
            "closing the copy asks nothing of the chat"
        );
        assert!(app.card_state(lead.id).unwrap().existence.is_open());
    }
}

#[test]
fn saved_whitespace_copy_is_retired_and_its_channel_admitted() {
    if isolated("saved_whitespace_copy_is_retired_and_its_channel_admitted") {
        return;
    }
    exercise_retained_copy(" ", "", Healed::Retired(None));
}

#[test]
fn saved_copy_text_moves_to_its_pane_when_that_draft_is_empty() {
    if isolated("saved_copy_text_moves_to_its_pane_when_that_draft_is_empty") {
        return;
    }
    exercise_retained_copy(
        "Words typed before the reboot",
        "",
        Healed::Retired(Some("Words typed before the reboot")),
    );
}

#[test]
fn saved_copy_beside_a_pane_with_its_own_draft_stays_closable_without_blocking() {
    if isolated("saved_copy_beside_a_pane_with_its_own_draft_stays_closable_without_blocking") {
        return;
    }
    exercise_retained_copy(
        "Words typed before the reboot",
        "Words typed since",
        Healed::Kept,
    );
}

#[test]
fn retained_copy_stays_readable_and_closable_after_its_pane_retires() {
    if isolated("retained_copy_stays_readable_and_closable_after_its_pane_retires") {
        return;
    }
    let (mut app, active, hidden, mut lead, sibling, identity) = channel_with_sibling();
    let old = chat_session(&lead);
    let copy = add_saved_copy(&mut app, hidden, &lead, &old);
    let CardKind::Chat(replacement) = &mut lead.kind else {
        unreachable!()
    };
    replacement.launch.session_id = Some("replacement-thread".into());
    let canonical = current_owner(&mut lead);
    app.card_state_mut(lead.id).unwrap().kind = lead.kind.clone();
    let text = "Draft for the original conversation  ";
    let file = crate::chat::Attachment::file("/fixture-project/notes.txt");
    app.chat_ui = chat_ui::State::with_draft_attachments(
        HashMap::from([(copy, text.into())]),
        HashMap::from([(copy, vec![file.clone()])]),
    );
    let mut app = reload(&app.persistent_workspace());
    let daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: canonical.clone(),
        canonical: canonical.clone(),
        refuse_lineage: false,
        attachable: vec![chat_session(&sibling)],
    }));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    assert!(!app.is_retained_chat_copy(lead.id));
    assert!(
        app.waits_on_update_recovery(),
        "the shared chats still wait"
    );

    let mut view = View::empty(hidden);
    view.panes = vec![lead.clone(), sibling.clone()];
    let mut model = model(identity, active, hidden, view);
    admit(&mut app, active, hidden, model.clone());
    assert!(daemon.requests().contains(&canonical));
    assert!(visible_text(&app, copy).contains(chat_ui::RETAINED_COPY_TITLE));

    let view = &mut model.views[1];
    view.panes.retain(|pane| pane.id != lead.id);
    view.retired.push(lead.id);
    view.revision += 1;
    model.sequence += 1;
    let read = app.apply_workspace_model_update(ModelUpdate::Read(model.clone()));
    settle(&mut app, read);
    assert!(!app.card_state(lead.id).unwrap().existence.is_open());

    let check_copy = |app: &mut Cagents| {
        assert!(app.workspace.card(copy).is_some());
        assert!(!app.waits_on_update_recovery());
        let visible = visible_text(app, copy);
        assert!(
            visible.contains(chat_ui::RETAINED_COPY_TITLE)
                && visible.contains("Close copy")
                && visible.contains(text)
                && visible.contains(&file.label()),
            "{visible}"
        );
        assert_eq!(
            app.persistent_workspace().chat_draft_attachments[&copy],
            [file.clone()]
        );
    };
    check_copy(&mut app);

    let mut restored = reload(&app.persistent_workspace());
    let startup = restored.initialize_runtimes();
    settle(&mut restored, startup);
    admit(&mut restored, active, hidden, model);
    check_copy(&mut restored);
    let attached = daemon.requests();
    let close = restored.update(Message::CloseCard(copy));
    let mut committed = false;
    settle_observing(&mut restored, close, |_, message| {
        if matches!(message, Message::CommitClose(id) if id == copy) {
            assert!(!committed, "closing a saved copy must commit once");
            committed = true;
        }
        Some(message)
    });
    assert!(committed);
    assert!(!restored.card_state(copy).unwrap().existence.is_open());
    assert!(!restored.durable.pending_chat_admissions.contains_key(&copy));
    assert_eq!(daemon.requests(), attached);
}

/// Two reboots can leave two copies beside one lead. Only one copy's text
/// moves to the lead's empty draft; the other stays a copy, so neither text
/// replaces the other.
#[test]
fn two_saved_copies_never_overwrite_each_others_text() {
    if isolated("two_saved_copies_never_overwrite_each_others_text") {
        return;
    }
    let (mut app, active, hidden, mut lead, sibling, identity) = channel_with_sibling();
    let old = chat_session(&lead);
    let canonical_lead = current_owner(&mut lead);
    app.card_state_mut(lead.id).unwrap().kind = lead.kind.clone();
    let first = add_saved_copy(&mut app, hidden, &lead, &old);
    let second = add_saved_copy(&mut app, hidden, &lead, &old);
    let texts = HashSet::from(["First kept text", "Second kept text"]);
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([
        (first, "First kept text".to_owned()),
        (second, "Second kept text".to_owned()),
    ]));
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.shared_views = State::for_workspace(&app.durable);
    let mut app = reload(&app.persistent_workspace());
    let _daemon = ScriptedDaemon::with_upgrade(Some(UpgradeScript {
        source: canonical_lead.clone(),
        canonical: canonical_lead,
        refuse_lineage: false,
        attachable: vec![chat_session(&sibling)],
    }));
    let startup = app.initialize_runtimes();
    settle(&mut app, startup);
    let mut view = View::empty(hidden);
    view.panes.push(lead.clone());
    view.panes.push(sibling.clone());
    let model = model(identity, active, hidden, view);
    admit(&mut app, active, hidden, model);
    assert!(app.shared_views.blocked.is_empty());
    let saved = app.persistent_workspace();
    let open = [first, second]
        .into_iter()
        .filter(|copy| app.card_state(*copy).unwrap().existence.is_open())
        .collect::<Vec<_>>();
    assert_eq!(open.len(), 1, "one copy moved, one stays");
    let kept = saved.chat_drafts.get(&open[0]).map(String::as_str).unwrap();
    let moved = saved.chat_drafts.get(&lead.id).map(String::as_str).unwrap();
    assert_eq!(HashSet::from([kept, moved]), texts, "no text is lost");
    assert!(visible_text(&app, open[0]).contains(chat_ui::RETAINED_COPY_TITLE));
}
