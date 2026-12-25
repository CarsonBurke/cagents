use super::*;
use cagents::{
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalId},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, TerminalDescriptor, read_frame, write_frame,
    },
};
use std::{os::unix::net::UnixStream, thread};

const WAIT: Duration = Duration::from_secs(8);
const RETRY: Duration = Duration::from_millis(20);
const RECONNECT: Reconnect = Reconnect {
    first: RETRY,
    longest: RETRY,
};

struct Host {
    socket: UnixStream,
    proof: HostSessionProof,
    registry: uuid::Uuid,
}

impl Host {
    fn pair() -> (Self, UnixStream) {
        let registry = uuid::Uuid::new_v4();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new(registry.to_string()),
            boot_id: BootId::new("fixture-boot"),
            host_incarnation: HostIncarnation::new(registry.to_string()),
        };
        Self::pair_for(registry, proof)
    }

    fn pair_for(registry: uuid::Uuid, proof: HostSessionProof) -> (Self, UnixStream) {
        let (socket, client) = UnixStream::pair().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        socket.set_write_timeout(Some(WAIT)).unwrap();
        (
            Self {
                socket,
                proof,
                registry,
            },
            client,
        )
    }

    fn handshake(&mut self) {
        let request: ClientEnvelope = read_frame(&mut self.socket).unwrap().unwrap();
        assert!(matches!(request.request, ClientRequest::Connect { .. }));
        self.respond(
            request.request_id,
            ServerResponse::Connected {
                proof: self.proof.clone(),
                resumed: Vec::new(),
            },
        );
    }

    fn read_request(&mut self) -> ClientEnvelope {
        let request: ClientEnvelope = read_frame(&mut self.socket).unwrap().unwrap();
        assert_eq!(request.proof.as_ref(), Some(&self.proof));
        request
    }

    fn request(&mut self, expected: ClientRequest) -> u64 {
        let request = self.read_request();
        assert_eq!(request.request, expected);
        request.request_id
    }

    fn send(&mut self, request_id: Option<u64>, message: ServerMessage) {
        write_frame(
            &mut self.socket,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id,
                proof: self.proof.clone(),
                message,
            },
        )
        .unwrap();
    }

    fn respond(&mut self, request: u64, response: ServerResponse) {
        self.send(Some(request), ServerMessage::Response { response });
    }

    fn list_request(&mut self) -> u64 {
        let watch = self.request(ClientRequest::WatchTerminals);
        self.respond(watch, ServerResponse::Accepted);
        self.request(ClientRequest::ListPage { after: None })
    }

    fn list(&mut self, request: u64, terminals: Vec<TerminalDescriptor>) {
        self.respond(
            request,
            ServerResponse::ListedPage {
                terminals,
                complete: true,
            },
        );
    }

    fn workspace_snapshot(&mut self, request: u64) {
        self.workspace_baseline(request, 1);
    }

    fn workspace_baseline(&mut self, request: u64, sequence: u64) {
        self.workspace_state(
            request,
            WorkspaceModel {
                sequence,
                ..WorkspaceModel::default()
            },
        );
    }

    fn workspace_state(&mut self, request: u64, mut model: WorkspaceModel) {
        model.identity = self.registry;
        self.respond(
            request,
            ServerResponse::WorkspaceSnapshot {
                model,
                closed: Vec::new(),
            },
        );
    }

    fn agent_labels(&mut self, request: u64, labels: Vec<(crate::model::AgentId, String)>) {
        self.respond(
            request,
            ServerResponse::WorkspaceMetadata(
                crate::workspace_model::metadata::Reply::AgentLabels {
                    identity: self.registry,
                    labels,
                },
            ),
        );
    }

    fn refuse(&mut self, request: u64) {
        self.send(
            Some(request),
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::Internal,
                "fixture read refused",
                true,
            )),
        );
    }

    fn terminal_created(&mut self, terminal: TerminalDescriptor) {
        self.send(None, ServerMessage::TerminalCreated { terminal });
    }

    fn workspace_edge(&mut self, sequence: u64) -> ChannelId {
        let id = ChannelId::new();
        self.delete_channel_edge(sequence, id);
        id
    }

    fn delete_channel_edge(&mut self, sequence: u64, id: ChannelId) {
        self.send(
            None,
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit: ModelEdit::DeleteChannel { id },
                effects: EditEffects {
                    removed_channels: vec![id],
                    ..EditEffects::default()
                },
            },
        );
    }

    fn shutdown(&mut self) {
        self.send(None, ServerMessage::HostShuttingDown);
    }
}

fn descriptor() -> TerminalDescriptor {
    TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/fixture/project"),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    )
}

fn observer(
    client: UnixStream,
    model: async_channel::Sender<ModelUpdate>,
    inventory: async_channel::Sender<InventoryObservation>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut client = ControlClient::from_stream(client).unwrap();
        assert!(matches!(
            observe_with_client(
                Some(&model),
                Some(&inventory),
                &mut client,
                RETRY,
                Some(SHARED_OBSERVATION_BUDGET),
                None
            ),
            Err(ObserveFailure::Connection(ControlError::ConnectionClosed))
        ));
    })
}

/// Fixture daemon connections, handed out per observer.
///
/// After a split, the dedicated inventory observer connects from its own
/// thread while the workspace observer reconnects on the original one. A
/// single queue would let whichever reconnects first, after its peer shuts
/// down, take the peer meant for the other, depending only on when the
/// scheduler starts the inventory thread.
struct Connections {
    workspace: Mutex<VecDeque<UnixStream>>,
    inventory: Mutex<VecDeque<UnixStream>>,
}

impl Connections {
    fn new(
        workspace: impl IntoIterator<Item = UnixStream>,
        inventory: impl IntoIterator<Item = UnixStream>,
    ) -> Self {
        Self {
            workspace: Mutex::new(workspace.into_iter().collect()),
            inventory: Mutex::new(inventory.into_iter().collect()),
        }
    }

    fn connect(&self) -> Result<ControlClient, ControlError> {
        let queue = if thread::current().name() == Some(INVENTORY_OBSERVER_THREAD) {
            &self.inventory
        } else {
            &self.workspace
        };
        let socket = queue
            .lock()
            .unwrap()
            .pop_front()
            .ok_or(ControlError::ConnectionClosed)?;
        ControlClient::from_stream(socket)
    }
}

async fn recv<T>(receiver: &async_channel::Receiver<T>) -> T {
    tokio::time::timeout(WAIT, receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn both_watches_share_one_handshake_and_rebaseline_on_a_replacement_connection() {
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    for _ in 0..2 {
        let (mut host, socket) = Host::pair();
        let reader = observer(socket, model.clone(), inventory.clone());
        host.handshake();

        let watch = host.request(ClientRequest::WatchWorkspaceModel);
        host.workspace_edge(2);
        host.workspace_snapshot(watch);

        let terminal = descriptor();
        let id = terminal.session.id;
        let watch = host.request(ClientRequest::WatchTerminals);
        host.terminal_created(terminal);
        host.respond(watch, ServerResponse::Accepted);
        let list = host.request(ClientRequest::ListPage { after: None });
        host.list(list, Vec::new());

        assert!(matches!(
            recv(&inventory_updates).await,
            InventoryObservation::Snapshot(listed) if listed.is_empty()
        ));
        assert!(matches!(
            recv(&inventory_updates).await,
            InventoryObservation::Created(created) if created[0].session.id == id
        ));
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::ConnectedClosed { model, .. } if model.identity == host.registry
        ));
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::Changed { sequence: 2, changes, .. } if changes.identity == Some(host.registry)
        ));
        host.shutdown();
        reader.join().unwrap();
    }
}

#[tokio::test]
async fn a_workspace_watch_refusal_leaves_terminal_inventory_live() {
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    let (mut host, socket) = Host::pair();
    let reader = observer(socket, model, inventory);
    host.handshake();

    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    // The daemon may have registered the watch before failing to read the
    // snapshot. Do not publish model edges from an unestablished registry.
    host.workspace_edge(9);
    host.send(
        Some(watch),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::Internal,
            crate::workspace_model::REGISTRY_UNAVAILABLE,
            false,
        )),
    );

    let terminal = descriptor();
    let id = terminal.session.id;
    let list = host.list_request();
    host.terminal_created(terminal);
    host.list(list, Vec::new());

    assert!(matches!(recv(&updates).await, ModelUpdate::Unavailable(_)));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed.is_empty()
    ));
    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    host.workspace_snapshot(watch);
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Created(created) if created[0].session.id == id
    ));
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { .. }
    ));
    host.shutdown();
    reader.join().unwrap();
}

#[tokio::test]
async fn a_reopening_workspace_keeps_terminal_inventory_and_cannot_carry_model_edges() {
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    let (mut host, socket) = Host::pair();
    let reader = thread::spawn(move || {
        let mut client = ControlClient::from_stream(socket).unwrap();
        assert!(matches!(
            observe_with_client(
                Some(&model),
                Some(&inventory),
                &mut client,
                RETRY,
                Some(SHARED_OBSERVATION_BUDGET),
                None,
            ),
            Err(ObserveFailure::Request {
                error: ControlError::UnexpectedMessage {
                    actual: "workspace_model_edited",
                    ..
                },
                pending_workspace: None,
            })
        ));
    });
    host.handshake();

    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    host.send(
        Some(watch),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::Internal,
            crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE,
            false,
        )),
    );
    let opt_in = host.request(ClientRequest::ReadWorkspaceMetadata {
        query: crate::workspace_model::metadata::Query::Identity,
    });
    host.send(
        Some(opt_in),
        ServerMessage::Error(ProtocolError::new(
            ProtocolErrorCode::StoreBusy,
            crate::workspace_model::REOPENING_WATCH_AVAILABLE,
            true,
        )),
    );
    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    host.workspace_snapshot(watch);
    let labels = host.request(ClientRequest::ReadWorkspaceMetadata {
        query: crate::workspace_model::metadata::Query::AgentLabels,
    });
    let label = (crate::model::AgentId::new(), "Retained task".into());
    host.agent_labels(labels, vec![label.clone()]);

    let list = host.list_request();
    let terminal = descriptor();
    let terminal_id = terminal.session.id;
    host.terminal_created(terminal);
    host.list(list, Vec::new());

    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedReopening { model, proof, .. }
            if model.identity == host.registry && proof == host.proof
    ));
    assert!(matches!(recv(&updates).await, ModelUpdate::AgentLabels(labels) if labels == [label]));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed.is_empty()
    ));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Created(created) if created[0].session.id == terminal_id
    ));

    host.workspace_edge(2);
    reader.join().unwrap();
    assert!(updates.try_recv().is_err());
}

#[tokio::test]
async fn a_slow_terminal_consumer_keeps_creations_and_does_not_block_workspace_edges() {
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    let (mut host, socket) = Host::pair();
    let reader = observer(socket, model, inventory);
    host.handshake();

    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    host.workspace_snapshot(watch);
    let list = host.list_request();
    host.list(list, Vec::new());
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { .. }
    ));

    let terminal = descriptor();
    let id = terminal.session.id;
    host.terminal_created(terminal);
    host.workspace_edge(2);
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence: 2, .. }
    ));
    // The terminal receiver has not drained even its first snapshot. The
    // observer still delivered the other topic's incremental edge.
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed.is_empty()
    ));

    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Created(created) if created[0].session.id == id
    ));
    host.shutdown();
    reader.join().unwrap();
}

#[test]
fn terminal_overflow_retains_exact_creations_and_workspace_edges() {
    let (mut host, socket) = Host::pair();
    let terminals = [descriptor(), descriptor()];
    let terminal_ids = terminals.each_ref().map(|terminal| terminal.session.id);
    let fixture = thread::spawn(move || {
        host.handshake();
        let inventory = host.request(ClientRequest::WatchTerminals);
        host.respond(inventory, ServerResponse::Accepted);
        host.request(ClientRequest::WatchWorkspaceModel);
        let [one, two] = terminals;
        host.terminal_created(one);
        let removed = host.workspace_edge(2);
        host.terminal_created(two);
        removed
    });
    let mut client = ControlClient::from_stream(socket).unwrap();
    client.prepare_window_watch(WindowWatch::Inventory, 1);
    client.prepare_window_watch(WindowWatch::Workspace, 1);
    client.watch_terminals().unwrap();
    assert!(matches!(
        client.watch_workspace_state(),
        Err(ControlError::TerminalObservationOverflow)
    ));
    assert_eq!(
        client
            .take_window_terminal_creations()
            .into_iter()
            .map(|terminal| terminal.session.id)
            .collect::<Vec<_>>(),
        terminal_ids
    );
    let removed = fixture.join().unwrap();
    assert!(matches!(
        client.take_window_workspace_edges().pop_front(),
        Some(edge) if edge.effects.removed_channels == [removed]
    ));
}

#[derive(Clone, Copy)]
enum SplitCause {
    InventoryPage,
    InventoryWatch,
    WorkspacePartial,
    WorkspaceSlow,
    WorkspaceOverflow,
}

#[tokio::test]
async fn a_withheld_inventory_page_preserves_workspace_effects_on_dedicated_fallback() {
    check_dedicated_fallback(SplitCause::InventoryPage, false).await;
}

#[tokio::test]
async fn a_withheld_inventory_watch_recovers_on_a_dedicated_connection() {
    check_dedicated_fallback(SplitCause::InventoryWatch, false).await;
}

#[tokio::test]
async fn a_partial_workspace_snapshot_still_allows_the_dedicated_inventory() {
    check_dedicated_fallback(SplitCause::WorkspacePartial, false).await;
}

#[tokio::test]
async fn a_workspace_snapshot_slower_than_the_shared_budget_works_on_dedicated_fallback() {
    check_dedicated_fallback(SplitCause::WorkspaceSlow, false).await;
}

#[tokio::test]
async fn the_edge_that_overflows_the_workspace_staging_queue_survives_fallback() {
    check_dedicated_fallback(SplitCause::WorkspaceOverflow, false).await;
}

#[tokio::test]
async fn a_changed_daemon_incarnation_does_not_receive_the_previous_connection_edges() {
    check_dedicated_fallback(SplitCause::InventoryPage, true).await;
}

async fn check_dedicated_fallback(cause: SplitCause, replace_daemon: bool) {
    use std::{io::Write, net::Shutdown};

    const BUDGET: Duration = Duration::from_millis(400);
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    let (mut shared, original) = Host::pair();
    let mut replacement_proof = shared.proof.clone();
    if replace_daemon {
        // The registry, session ID and boot ID all stay the same.
        replacement_proof.host_incarnation = HostIncarnation::new("replacement-daemon");
    }
    let (dedicated_workspace, workspace_client) =
        Host::pair_for(shared.registry, replacement_proof.clone());
    let (dedicated_inventory, inventory_client) =
        Host::pair_for(shared.registry, replacement_proof);
    let reader = thread::spawn(move || {
        let connections = Connections::new([original, workspace_client], [inventory_client]);
        let connect = || connections.connect();
        run_window_observers(&model, Some(&inventory), &connect, RECONNECT, BUDGET);
    });

    shared.handshake();
    let watch = shared.request(ClientRequest::WatchWorkspaceModel);
    let mut buffered = Vec::new();
    match cause {
        SplitCause::InventoryPage | SplitCause::InventoryWatch | SplitCause::WorkspaceOverflow => {
            shared.workspace_snapshot(watch);
            let terminals = shared.request(ClientRequest::WatchTerminals);
            let count = if matches!(cause, SplitCause::WorkspaceOverflow) {
                WIRE_BACKLOG as u64 + 1
            } else {
                1
            };
            for sequence in 2..=count + 1 {
                buffered.push((sequence, shared.workspace_edge(sequence)));
            }
            if matches!(cause, SplitCause::InventoryPage) {
                shared.respond(terminals, ServerResponse::Accepted);
                shared.request(ClientRequest::ListPage { after: None });
            }
            assert!(matches!(
                recv(&updates).await,
                ModelUpdate::ConnectedClosed { .. }
            ));
        }
        SplitCause::WorkspacePartial => {
            shared.socket.write_all(&[0, 0]).unwrap();
            shared.socket.shutdown(Shutdown::Write).unwrap();
        }
        SplitCause::WorkspaceSlow => {}
    }
    // The old transport closes under the shared budget, before either
    // dedicated watch is admitted. The ordinary timeout is five seconds.
    shared
        .socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(
        read_frame::<ClientEnvelope>(&mut shared.socket)
            .unwrap()
            .is_none()
    );

    let baseline = buffered.last().map_or(1, |(sequence, _)| *sequence);
    let peers = [
        thread::spawn(move || {
            let mut host = dedicated_workspace;
            host.handshake();
            let watch = host.request(ClientRequest::WatchWorkspaceModel);
            if matches!(cause, SplitCause::WorkspaceSlow) {
                // A valid but slower answer still works on the dedicated
                // connection's ordinary deadline.
                thread::sleep(BUDGET + RETRY);
            }
            host.workspace_baseline(watch, baseline);
            host.workspace_edge(baseline + 1);
            host.shutdown();
        }),
        thread::spawn(move || {
            let mut host = dedicated_inventory;
            host.handshake();
            let watch = host.request(ClientRequest::WatchTerminals);
            host.respond(watch, ServerResponse::Accepted);
            let list = host.request(ClientRequest::ListPage { after: None });
            host.list(list, vec![descriptor()]);
            host.shutdown();
        }),
    ];

    if !replace_daemon {
        for (expected, removed) in buffered {
            assert!(matches!(
                recv(&updates).await,
                ModelUpdate::Changed { sequence, edit: ModelEdit::DeleteChannel { id }, changes }
                    if sequence == expected && id == removed && changes.effects.removed_channels == [removed]
            ));
        }
    }
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { .. }
    ));
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence, .. } if sequence == baseline + 1
    ));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(terminals) if terminals.len() == 1
    ));
    // Keep both observers connected until the fixture peers have written
    // their final shutdown frames.
    for peer in peers {
        peer.join().unwrap();
    }
    drop(updates);
    drop(inventory_updates);
    reader.join().unwrap();
}

#[tokio::test]
async fn a_slow_live_workspace_read_releases_terminal_observation() {
    check_live_projection_split(false).await;
}

#[tokio::test]
async fn terminal_overflow_preserves_the_active_edge_and_following_deletion_through_retry() {
    check_live_projection_split(true).await;
}

async fn check_live_projection_split(overflow: bool) {
    use crate::agent_execution::{Agent, Origin, Placement, Spec, Surface, Target};
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Change, Scope, View},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let budget = if overflow {
        Duration::from_secs(4)
    } else {
        Duration::from_millis(800)
    };
    let source = Scope::Channel(ChannelId::new());
    let destination_id = ChannelId::new();
    let destination = Scope::Channel(destination_id);
    let operation = uuid::Uuid::new_v4();
    let agents = if overflow {
        let placement = Placement::Channel(destination_id);
        vec![Agent {
            name: Some("fixture worker".into()),
            id: crate::model::AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: crate::agent::Provider::Codex,
                account: None,
                target: Target {
                    repository: "/fixture/project".into(),
                    directory: "/fixture/project".into(),
                    placement: Some(placement.clone()),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement,
            session: None,
            console: None,
            created_ms: 0,
            closed: false,
        }]
    } else {
        Vec::new()
    };
    let agent_id = agents.first().map(|agent| agent.id);
    let label_request = ClientRequest::ReadWorkspaceMetadata {
        query: crate::workspace_model::metadata::Query::AgentLabels,
    };
    let channels: Vec<_> = (1..=3)
        .map(|ordinal| ModelChannel {
            id: ChannelId::new(),
            repository: "/fixture/project".into(),
            title: format!("Deleted while reconnecting {ordinal}"),
            title_source: Default::default(),
            ordinal,
            checkout: None,
            internal: false,
            agent_title: None,
        })
        .collect();
    let edit = ModelEdit::ChangeView {
        scope: source.clone(),
        expected_revision: 4,
        operation,
        change: Change::Transfer {
            id: CardId::new(),
            destination: destination.clone(),
            before: None,
        },
    };
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::unbounded();
    let (mut shared, original) = Host::pair();
    let (inventory_host, inventory_client) = Host::pair_for(shared.registry, shared.proof.clone());
    let mut dedicated = vec![inventory_host];
    let mut workspace_clients = vec![original];
    for _ in 0..if overflow { 5 } else { 1 } {
        let (host, client) = Host::pair_for(shared.registry, shared.proof.clone());
        dedicated.push(host);
        workspace_clients.push(client);
    }
    let reader = thread::spawn(move || {
        let connections = Connections::new(workspace_clients, [inventory_client]);
        let connect = || connections.connect();
        run_window_observers(&model, Some(&inventory), &connect, RECONNECT, budget);
    });

    shared.handshake();
    let watch = shared.request(ClientRequest::WatchWorkspaceModel);
    shared.workspace_state(
        watch,
        WorkspaceModel {
            sequence: 1,
            channels: channels.clone(),
            ..WorkspaceModel::default()
        },
    );
    let list = shared.list_request();
    shared.list(list, Vec::new());
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { .. }
    ));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed.is_empty()
    ));
    shared.send(
        None,
        ServerMessage::WorkspaceModelEdited {
            sequence: 2,
            edit,
            effects: EditEffects {
                views: [source.clone(), destination.clone()]
                    .into_iter()
                    .map(|scope| ViewRevision {
                        scope,
                        before: Some(4),
                        after: Some(5),
                    })
                    .collect(),
                agents,
                ..EditEffects::default()
            },
        },
    );
    if overflow {
        let labels = shared.request(label_request.clone());
        shared.agent_labels(labels, Vec::new());
        assert!(
            matches!(recv(&updates).await, ModelUpdate::AgentLabels(labels) if labels.is_empty())
        );
    }
    let read = shared.request(ClientRequest::ReadWorkspaceView {
        scope: source.clone(),
    });
    if !overflow {
        // Spend part of the edge's budget on the first successful RPC.
        thread::sleep(Duration::from_millis(450));
    }
    let mut view = View::empty(source.clone());
    view.revision = 5;
    shared.respond(
        read,
        ServerResponse::WorkspaceView {
            view: Some(view),
            sequence: 2,
        },
    );
    let next_read = ClientRequest::ReadWorkspaceView {
        scope: destination.clone(),
    };
    shared.request(next_read);
    let removed = shared.workspace_edge(3);
    let terminal_ids: Vec<_> = (0..if overflow { WIRE_BACKLOG + 1 } else { 1 })
        .map(|_| {
            let terminal = descriptor();
            let id = terminal.session.id;
            shared.terminal_created(terminal);
            id
        })
        .collect();
    let close_budget = if overflow {
        Duration::from_secs(2)
    } else {
        Duration::from_millis(650)
    };
    shared.socket.set_read_timeout(Some(close_budget)).unwrap();
    assert!(
        read_frame::<ClientEnvelope>(&mut shared.socket)
            .unwrap()
            .is_none()
    );

    let attempts = Arc::new(AtomicUsize::new(0));
    let mut peers = Vec::new();
    let (stop_inventory, stop) = crossbeam_channel::bounded::<()>(0);
    let (observed_after, after) = crossbeam_channel::bounded(1);
    let baseline = if overflow { 6 } else { 4 };
    let read_sequence = if overflow { 5 } else { baseline };
    let earlier_delete = channels[0].id;
    let catchup_delete = channels[2].id;
    for mut host in dedicated {
        let attempts = attempts.clone();
        let source = source.clone();
        let destination = destination.clone();
        let stop = stop.clone();
        let label_request = label_request.clone();
        let channels = channels.clone();
        let observed_after = observed_after.clone();
        peers.push(thread::spawn(move || {
            host.handshake();
            let mut request = host.read_request();
            if matches!(request.request, ClientRequest::WatchTerminals) {
                host.respond(request.request_id, ServerResponse::Accepted);
                let page = host.request(ClientRequest::ListPage { after: None });
                host.list(page, vec![descriptor()]);
                // Keep this watch alive while the workspace watch retries.
                stop.recv_timeout(WAIT).unwrap();
                host.shutdown();
                return;
            }

            let attempt = attempts.fetch_add(1, Ordering::AcqRel);
            if let Some(id) = agent_id.filter(|_| attempt < 2) {
                assert_eq!(request.request, label_request);
                if attempt == 0 {
                    host.refuse(request.request_id);
                    assert!(
                        read_frame::<ClientEnvelope>(&mut host.socket)
                            .unwrap()
                            .is_none()
                    );
                    return;
                }
                host.agent_labels(request.request_id, vec![(id, "fixture worker".into())]);
                request = host.read_request();
            }

            let mut model = WorkspaceModel {
                sequence: 3,
                channels,
                views: [source, destination]
                    .into_iter()
                    .map(|scope| {
                        let mut view = View::empty(scope);
                        view.revision = 6;
                        view
                    })
                    .collect(),
                ..WorkspaceModel::default()
            };
            let later_delete = model.channels[1].id;
            model.sequence = 4;
            model
                .channels
                .retain(|channel| channel.id != earlier_delete);
            if overflow {
                if attempt == 1 {
                    assert_eq!(request.request, ClientRequest::WatchWorkspaceModel);
                    host.delete_channel_edge(4, earlier_delete);
                    host.refuse(request.request_id);
                    assert!(
                        read_frame::<ClientEnvelope>(&mut host.socket)
                            .unwrap()
                            .is_none()
                    );
                    return;
                }

                model.sequence = 5;
                model.channels.retain(|channel| channel.id != later_delete);
                if attempt < 4 {
                    assert_eq!(request.request, ClientRequest::ReadWorkspaceSnapshot);
                    if attempt == 2 {
                        host.refuse(request.request_id);
                        assert!(
                            read_frame::<ClientEnvelope>(&mut host.socket)
                                .unwrap()
                                .is_none()
                        );
                        return;
                    }

                    // Catch up without subscribing while two batches are
                    // held, then keep the proved basis for the next Watch.
                    host.workspace_state(request.request_id, model);
                    let watch = host.request(ClientRequest::WatchWorkspaceModel);
                    host.delete_channel_edge(6, catchup_delete);
                    host.refuse(watch);
                    assert!(
                        read_frame::<ClientEnvelope>(&mut host.socket)
                            .unwrap()
                            .is_none()
                    );
                    return;
                }

                // The drained carry has room for a fresh atomic Watch.
                model.sequence = 6;
                model
                    .channels
                    .retain(|channel| channel.id != catchup_delete);
            }
            assert_eq!(request.request, ClientRequest::WatchWorkspaceModel);
            if !overflow {
                // This real deletion commits after the healthy replacement
                // subscribes, before its first snapshot reaches the window.
                host.delete_channel_edge(4, earlier_delete);
            }
            host.workspace_state(request.request_id, model);
            observed_after
                .send(host.workspace_edge(baseline + 1))
                .unwrap();
            host.shutdown();
        }));
    }

    for id in terminal_ids {
        assert!(matches!(
            recv(&inventory_updates).await,
            InventoryObservation::Created(created) if created[0].session.id == id
        ));
    }
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed.len() == 1
    ));
    if let Some(id) = agent_id {
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::AgentLabels(labels) if labels == [(id, "fixture worker".to_owned())]
        ));
    }
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence: 2, edit: ModelEdit::ChangeView { operation: applied, .. }, changes }
            if applied == operation
                && changes.views.observed.get(&source) == Some(&read_sequence)
                && changes.views.observed.get(&destination) == Some(&read_sequence)
    ));
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence: 3, edit: ModelEdit::DeleteChannel { id }, changes }
            if id == removed && changes.effects.removed_channels == [removed]
    ));
    if overflow {
        assert_delete(&updates, 4, earlier_delete).await;
        assert_delete(&updates, 6, catchup_delete).await;
    }
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { model, .. }
            if model.sequence == baseline && model.channels.len() == if overflow { 0 } else { 2 }
    ));
    if !overflow {
        assert_delete(&updates, 4, earlier_delete).await;
    }
    let removed = after.recv_timeout(WAIT).unwrap();
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence, edit: ModelEdit::DeleteChannel { id }, changes }
            if sequence == baseline + 1 && id == removed && changes.effects.removed_channels == [removed]
    ));
    assert_eq!(
        attempts.load(Ordering::Acquire),
        if overflow { 5 } else { 1 }
    );

    stop_inventory.send_timeout((), WAIT).unwrap();
    for peer in peers {
        peer.join().unwrap();
    }
    drop(updates);
    drop(inventory_updates);
    reader.join().unwrap();
}

async fn assert_delete(
    updates: &async_channel::Receiver<ModelUpdate>,
    expected: u64,
    removed: ChannelId,
) {
    assert!(matches!(
        recv(updates).await,
        ModelUpdate::Changed { sequence, edit: ModelEdit::DeleteChannel { id }, changes }
            if sequence == expected && id == removed && changes.effects.removed_channels == [removed]
    ));
}

#[tokio::test]
async fn clean_daemon_exit_during_a_request_reconnects_both_watches_together() {
    for announce in [false, true] {
        let (model, updates) = async_channel::unbounded();
        let (inventory, inventory_updates) = async_channel::unbounded();
        let (mut old, original) = Host::pair();
        let (mut next, replacement) = Host::pair();
        let reader = thread::spawn(move || {
            let connections = Connections::new([original, replacement], []);
            let connect = || connections.connect();
            run_window_observers(
                &model,
                Some(&inventory),
                &connect,
                RECONNECT,
                SHARED_OBSERVATION_BUDGET,
            );
        });
        old.handshake();
        let watch = old.request(ClientRequest::WatchWorkspaceModel);
        old.workspace_snapshot(watch);
        old.request(ClientRequest::WatchTerminals);
        if announce {
            old.shutdown();
        }
        drop(old);
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::ConnectedClosed { .. }
        ));

        next.handshake();
        let watch = next.request(ClientRequest::WatchWorkspaceModel);
        next.workspace_snapshot(watch);
        let list = next.list_request();
        next.list(list, Vec::new());
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::ConnectedClosed { model, .. } if model.identity == next.registry
        ));
        assert!(matches!(
            recv(&inventory_updates).await,
            InventoryObservation::Snapshot(_)
        ));
        next.shutdown();
        drop(updates);
        drop(inventory_updates);
        reader.join().unwrap();
    }
}

/// Another device's observer watches its workspace alone: the window's
/// terminal inventory stays its primary's.
#[tokio::test]
async fn a_device_observer_watches_only_the_workspace() {
    let (model, updates) = async_channel::unbounded();
    let (mut host, socket) = Host::pair();
    let reader = thread::spawn(move || {
        let connections = Connections::new([socket], []);
        run_device_observer(&model, &|| connections.connect());
    });
    host.handshake();
    let watch = host.request(ClientRequest::WatchWorkspaceModel);
    host.workspace_snapshot(watch);
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { model, .. } if model.identity == host.registry
    ));
    host.workspace_edge(2);
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence: 2, changes, .. } if changes.identity == Some(host.registry)
    ));
    // The window stops showing the device while its daemon is away: the
    // observer ends rather than reconnecting.
    host.shutdown();
    drop(host);
    drop(updates);
    reader.join().unwrap();
}

/// The primary is asked again at a steady pace; another device, ever more
/// slowly, up to a minute.
#[test]
fn another_device_is_asked_again_ever_more_slowly() {
    let primary: Vec<_> = (1..=8)
        .map(|failures| Reconnect::PRIMARY.after(failures))
        .collect();
    assert!(primary.iter().all(|delay| *delay == RECONNECT_DELAY));
    let device: Vec<_> = [1, 2, 3, 5, 6, 40, u32::MAX]
        .map(|failures| Reconnect::DEVICE.after(failures).as_secs())
        .to_vec();
    assert_eq!(device, [2, 4, 8, 32, 60, 60, 60]);
}
