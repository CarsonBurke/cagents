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
        self.respond(
            request,
            ServerResponse::WorkspaceSnapshot {
                model: WorkspaceModel {
                    identity: self.registry,
                    sequence,
                    ..WorkspaceModel::default()
                },
                closed: Vec::new(),
            },
        );
    }

    fn terminal_created(&mut self, terminal: TerminalDescriptor) {
        self.send(None, ServerMessage::TerminalCreated { terminal });
    }

    fn workspace_edge(&mut self, sequence: u64) {
        self.send(
            None,
            ServerMessage::WorkspaceModelEdited {
                sequence,
                edit: ModelEdit::DeleteChannel {
                    id: ChannelId::new(),
                },
                effects: EditEffects::default(),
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
                Some(SHARED_INVENTORY_BUDGET),
                None
            ),
            Err(ObserveFailure::Connection(ControlError::ConnectionClosed))
        ));
    })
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
    let (inventory, inventory_updates) = async_channel::bounded(INVENTORY_BACKLOG);
    for _ in 0..2 {
        let (mut host, socket) = Host::pair();
        let reader = observer(socket, model.clone(), inventory.clone());
        host.handshake();

        let watch = host.request(ClientRequest::WatchWorkspaceModel);
        host.workspace_edge(2);
        host.workspace_snapshot(watch);

        let terminal = descriptor();
        let id = terminal.session.id;
        let list = host.list_request();
        host.terminal_created(terminal);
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
    let (inventory, inventory_updates) = async_channel::bounded(INVENTORY_BACKLOG);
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
async fn a_slow_terminal_consumer_recovers_without_dropping_workspace_edges() {
    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::bounded(1);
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
    host.terminal_created(terminal.clone());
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

    let list = host.list_request();
    host.workspace_edge(3);
    host.list(list, vec![terminal]);
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(listed) if listed[0].session.id == id
    ));
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence: 3, .. }
    ));
    host.shutdown();
    reader.join().unwrap();
}

#[test]
fn overflow_during_a_response_rebaselines_only_inventory() {
    let (mut host, socket) = Host::pair();
    let fixture = thread::spawn(move || {
        host.handshake();
        let inventory = host.request(ClientRequest::WatchTerminals);
        host.respond(inventory, ServerResponse::Accepted);
        let watch = host.request(ClientRequest::WatchWorkspaceModel);
        host.terminal_created(descriptor());
        host.workspace_edge(2);
        host.terminal_created(descriptor());
        host.workspace_snapshot(watch);
    });
    let mut client = ControlClient::from_stream(socket).unwrap();
    client.prepare_window_watch(WindowWatch::Inventory, 1);
    client.prepare_window_watch(WindowWatch::Workspace, 1);
    client.watch_terminals().unwrap();
    client.watch_workspace_state().unwrap();
    assert!(matches!(
        client.next_window_observation(Instant::now() + WAIT),
        Ok(Some(WindowObservation::InventoryStale))
    ));
    assert!(matches!(
        client.next_window_observation(Instant::now() + WAIT),
        Ok(Some(WindowObservation::WorkspaceChanged(edge))) if edge.sequence == 2
    ));
    fixture.join().unwrap();
}

#[test]
fn workspace_overflow_during_a_response_fails_the_connection() {
    let (mut host, socket) = Host::pair();
    let fixture = thread::spawn(move || {
        host.handshake();
        host.request(ClientRequest::WatchWorkspaceModel);
        host.workspace_edge(2);
        host.workspace_edge(3);
    });
    let mut client = ControlClient::from_stream(socket).unwrap();
    client.prepare_window_watch(WindowWatch::Workspace, 1);
    assert!(matches!(
        client.watch_workspace_state(),
        Err(ControlError::WorkspaceObservationOverflow)
    ));
    fixture.join().unwrap();
}

#[tokio::test]
async fn a_withheld_inventory_page_preserves_workspace_effects_on_dedicated_fallback() {
    check_dedicated_fallback(true).await;
}

#[tokio::test]
async fn a_partial_workspace_snapshot_still_allows_the_dedicated_inventory() {
    check_dedicated_fallback(false).await;
}

async fn check_dedicated_fallback(stall_inventory: bool) {
    use std::{io::Write, net::Shutdown};

    let (model, updates) = async_channel::unbounded();
    let (inventory, inventory_updates) = async_channel::bounded(INVENTORY_BACKLOG);
    let (mut shared, original) = Host::pair();
    let (first, one) = Host::pair_for(shared.registry, shared.proof.clone());
    let (second, two) = Host::pair_for(shared.registry, shared.proof.clone());
    let reader = thread::spawn(move || {
        let clients = Mutex::new(VecDeque::from([original, one, two]));
        let connect = || {
            let socket = clients
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(ControlError::ConnectionClosed)?;
            ControlClient::from_stream(socket)
        };
        run_window_observers(
            &model,
            Some(&inventory),
            &connect,
            RETRY,
            Duration::from_millis(250),
        );
    });

    shared.handshake();
    let watch = shared.request(ClientRequest::WatchWorkspaceModel);
    if stall_inventory {
        shared.workspace_snapshot(watch);
        let terminals = shared.request(ClientRequest::WatchTerminals);
        shared.workspace_edge(2);
        shared.respond(terminals, ServerResponse::Accepted);
        shared.request(ClientRequest::ListPage { after: None });
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::ConnectedClosed { .. }
        ));
    } else {
        shared.socket.write_all(&[0, 0]).unwrap();
        shared.socket.shutdown(Shutdown::Write).unwrap();
    }
    // No peer was handed a second watch on the failed stream.
    assert!(
        read_frame::<ClientEnvelope>(&mut shared.socket)
            .unwrap()
            .is_none()
    );

    let next_sequence = if stall_inventory { 3 } else { 2 };
    let peers: Vec<_> = [first, second]
        .into_iter()
        .map(|mut host| {
            thread::spawn(move || {
                host.handshake();
                let watch = host.read_request();
                match watch.request {
                    ClientRequest::WatchWorkspaceModel => {
                        host.workspace_baseline(watch.request_id, next_sequence - 1);
                        host.workspace_edge(next_sequence);
                    }
                    ClientRequest::WatchTerminals => {
                        host.respond(watch.request_id, ServerResponse::Accepted);
                        let list = host.request(ClientRequest::ListPage { after: None });
                        host.list(list, vec![descriptor()]);
                    }
                    request => panic!("unexpected request on a dedicated observer: {request:?}"),
                }
                host.shutdown();
            })
        })
        .collect();

    if stall_inventory {
        assert!(matches!(
            recv(&updates).await,
            ModelUpdate::Changed {
                sequence: 2,
                edit: ModelEdit::DeleteChannel { .. },
                ..
            }
        ));
    }
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::ConnectedClosed { .. }
    ));
    assert!(matches!(
        recv(&updates).await,
        ModelUpdate::Changed { sequence, .. } if sequence == next_sequence
    ));
    assert!(matches!(
        recv(&inventory_updates).await,
        InventoryObservation::Snapshot(terminals) if terminals.len() == 1
    ));
    drop(updates);
    drop(inventory_updates);
    for peer in peers {
        peer.join().unwrap();
    }
    reader.join().unwrap();
}
