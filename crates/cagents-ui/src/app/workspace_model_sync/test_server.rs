//! A socket peer for scenarios delivering the real observer and publisher events.

use super::*;
use crate::terminal::ipc::{
    ClientEnvelope, ClientRequest, FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProtocolError,
    ProtocolErrorCode, ServerEnvelope, ServerMessage, ServerResponse,
    capabilities::{Capabilities, Capability},
    named::{Frame, NamedEnvelope, ReopenObservedProject, ReopenObservedProjectReply},
    read_frame, write_frame,
};
use crate::workspace_model::metadata::{Query, Reply};
use crate::workspace_model::views::{Change, Scope, View};

/// Gives a channel of `model` the title `edit` leaves it, by the rule the
/// registry follows: a conversation never renames what a person named.
pub(in crate::app) fn retitle(model: &mut WorkspaceModel, edit: &ModelEdit) {
    let (id, title, source) = match edit {
        ModelEdit::RetitleChannel { id, title } => {
            (id, title, crate::model::ChannelTitleSource::Manual)
        }
        ModelEdit::SuggestChannelTitle { id, title, source }
        | ModelEdit::SuggestConversationTitle {
            id, title, source, ..
        } => (id, title, *source),
        _ => return,
    };
    if let Some(channel) = model.channels.iter_mut().find(|channel| channel.id == *id)
        && (source.is_given() || channel.title_source.accepts_refresh(&channel.title, source))
    {
        channel.title.clone_from(title);
        channel.title_source = source;
    }
}

pub(super) fn publisher_reply(
    peer: &mut std::os::unix::net::UnixStream,
    proof: &crate::model::HostSessionProof,
    request_id: u64,
    message: ServerMessage,
) {
    write_frame(
        peer,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof.clone(),
            message,
        },
    )
    .unwrap();
}

pub(super) fn publisher_connection(
    serve: impl FnOnce(&mut std::os::unix::net::UnixStream, &crate::model::HostSessionProof)
    + Send
    + 'static,
) -> (ControlClient, std::thread::JoinHandle<()>) {
    publisher_connection_with(Capabilities::default(), serve)
}

pub(super) fn named_project_publisher(
    serve: impl FnOnce(&mut std::os::unix::net::UnixStream, &crate::model::HostSessionProof)
    + Send
    + 'static,
) -> (ControlClient, std::thread::JoinHandle<()>) {
    publisher_connection_with(Capabilities::only(Capability::ReopenObservedProject), serve)
}

/// A daemon that answers one question about a checkout's channel with
/// `reply`, and the read of the model that follows with `model`.
pub(super) fn checkout_channel_publisher(
    expected: crate::terminal::ipc::named::CheckoutChannel,
    reply: crate::terminal::ipc::named::CheckoutChannelReply,
    model: WorkspaceModel,
) -> (ControlClient, std::thread::JoinHandle<()>) {
    publisher_connection_with(
        Capabilities::only(Capability::CheckoutChannel),
        move |peer, proof| {
            let Frame::Named(frame) = FrameCodec::new(MAX_FRAME_BYTES)
                .read_decoding(peer, Frame::<ClientEnvelope>::decode)
                .unwrap()
                .unwrap()
            else {
                panic!("the question must use negotiated framing");
            };
            assert_eq!(frame.capability(), Some(Capability::CheckoutChannel));
            assert_eq!(
                frame
                    .decode_payload::<crate::terminal::ipc::named::CheckoutChannel>()
                    .unwrap(),
                expected
            );
            let response = NamedEnvelope::new(
                PROTOCOL_VERSION,
                frame.request_id,
                proof.clone(),
                Capability::CheckoutChannel,
                reply,
            )
            .unwrap();
            write_frame(peer, &response.wire()).unwrap();
            let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            publisher_reply(
                peer,
                proof,
                read.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceModel { model },
                },
            );
        },
    )
}

fn publisher_connection_with(
    capabilities: Capabilities,
    serve: impl FnOnce(&mut std::os::unix::net::UnixStream, &crate::model::HostSessionProof)
    + Send
    + 'static,
) -> (ControlClient, std::thread::JoinHandle<()>) {
    let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: "publisher-refusal".into(),
            boot_id: "boot".into(),
            host_incarnation: "owner".into(),
        };
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        let welcome = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(hello.request_id),
            proof: proof.clone(),
            message: ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        };
        if capabilities == Capabilities::default() {
            write_frame(&mut peer, &welcome).unwrap();
        } else {
            write_frame(&mut peer, &capabilities.with_frame(welcome)).unwrap();
        }
        serve(&mut peer, &proof);
    });
    (ControlClient::from_stream(stream).unwrap(), server)
}

pub(super) fn read_observed_project_reopen(
    peer: &mut std::os::unix::net::UnixStream,
    proof: &crate::model::HostSessionProof,
) -> (u64, ReopenObservedProject) {
    let Frame::Named(frame) = FrameCodec::new(MAX_FRAME_BYTES)
        .read_decoding(peer, Frame::<ClientEnvelope>::decode)
        .unwrap()
        .unwrap()
    else {
        panic!("the project reopen must use negotiated framing");
    };
    assert_eq!(frame.version, PROTOCOL_VERSION);
    assert_eq!(&frame.proof, proof);
    assert_eq!(frame.capability(), Some(Capability::ReopenObservedProject));
    (frame.request_id, frame.decode_payload().unwrap())
}

fn observe_fixture(
    model: WorkspaceModel,
    closed: Vec<CardId>,
    edge: Option<ModelEdge>,
    after_views: Vec<View>,
) -> Vec<ModelUpdate> {
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(request.request, ClientRequest::WatchWorkspaceModel);
        let identity = model.identity;
        let labels: Vec<_> = model
            .agents
            .iter()
            .chain(edge.iter().flat_map(|edge| &edge.effects.agents))
            .map(|agent| (agent.id, agent.name.clone().unwrap_or_default()))
            .collect();
        let has_initial_agents = !model.agents.is_empty();
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Response {
                response: ServerResponse::WorkspaceSnapshot { model, closed },
            },
        );
        let send_labels = |peer: &mut std::os::unix::net::UnixStream| {
            let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ReadWorkspaceMetadata {
                    query: Query::AgentLabels,
                },
            );
            publisher_reply(
                peer,
                proof,
                request.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(Reply::AgentLabels {
                        identity,
                        labels: labels.clone(),
                    }),
                },
            );
        };
        if has_initial_agents {
            send_labels(peer);
        }
        if let Some(ModelEdge {
            sequence,
            edit,
            effects,
        }) = edge
        {
            let needs_labels = !has_initial_agents && !effects.agents.is_empty();
            write_frame(
                peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: proof.clone(),
                    message: ServerMessage::WorkspaceModelEdited {
                        sequence,
                        edit,
                        effects,
                    },
                },
            )
            .unwrap();
            if needs_labels {
                send_labels(peer);
            }
            for view in after_views {
                reply_to_view_read(peer, proof, view, sequence);
            }
        }
    });
    let (updates, received) = async_channel::unbounded();
    // The fixture ends the subscription once its scripted replies are sent.
    assert!(
        observe_with_client(
            Some(&updates),
            None,
            &mut client,
            Duration::from_secs(1),
            None,
            None
        )
        .is_err()
    );
    drop(client);
    server.join().unwrap();
    std::iter::from_fn(|| received.try_recv().ok()).collect()
}

pub(in crate::app) fn connected(model: WorkspaceModel) -> ModelUpdate {
    connected_with_closed(model, vec![])
}

pub(in crate::app) fn unavailable_registry() -> ModelUpdate {
    let (mut client, server) = publisher_connection(|peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(request.request, ClientRequest::WatchWorkspaceModel);
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::Internal,
                crate::workspace_model::REGISTRY_UNAVAILABLE,
                false,
            )),
        );
    });
    let (updates, received) = async_channel::unbounded();
    let deadline = Instant::now() + Duration::from_secs(5);
    let watch = WorkspaceObservation::start(&mut client, &updates, Some(deadline), &mut None);
    server.join().unwrap();
    assert!(matches!(watch, Ok(None)));
    received
        .try_recv()
        .expect("the observer reports the outage")
}

pub(in crate::app) fn connected_with_closed(
    model: WorkspaceModel,
    closed: Vec<CardId>,
) -> ModelUpdate {
    observe_fixture(model, closed, None, vec![])
        .into_iter()
        .find(|update| matches!(update, ModelUpdate::ConnectedClosed { .. }))
        .expect("the observer reports a connection")
}

pub(in crate::app) fn observed(
    model: &WorkspaceModel,
    sequence: u64,
    edit: ModelEdit,
    effects: EditEffects,
) -> ModelUpdate {
    observed_with_views(model, sequence, edit, effects, vec![])
}

pub(in crate::app) fn observed_with_views(
    model: &WorkspaceModel,
    sequence: u64,
    edit: ModelEdit,
    effects: EditEffects,
    after_views: Vec<View>,
) -> ModelUpdate {
    observe_fixture(
        model.clone(),
        vec![],
        Some(ModelEdge {
            sequence,
            edit,
            effects,
        }),
        after_views,
    )
    .into_iter()
    .find(|update| matches!(update, ModelUpdate::Changed { .. }))
    .expect("the observer reports the registry's edge")
}

fn reply_to_view_read(
    peer: &mut std::os::unix::net::UnixStream,
    proof: &crate::model::HostSessionProof,
    view: View,
    sequence: u64,
) {
    let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
    assert_eq!(
        request.request,
        ClientRequest::ReadWorkspaceView {
            scope: view.scope.clone(),
        },
    );
    publisher_reply(
        peer,
        proof,
        request.request_id,
        ServerMessage::Response {
            response: ServerResponse::WorkspaceView {
                view: Some(view),
                sequence,
            },
        },
    );
}

/// The publisher's receipt for a test that supplies any independent reads itself.
pub(in crate::app) fn published(
    request: ModelRequest,
    receipt: EditReceipt,
    after_views: Vec<View>,
) -> ModelUpdate {
    let mut events = publish_updates(request, receipt, after_views);
    let receipt = events.pop().expect("the publisher reports its receipt");
    assert!(events.is_empty() || matches!(events.as_slice(), [ModelUpdate::Read(_)]));
    receipt
}

pub(in crate::app) fn publish_updates(
    request: ModelRequest,
    receipt: EditReceipt,
    after_views: Vec<View>,
) -> Vec<ModelUpdate> {
    let model = WorkspaceModel {
        identity: receipt.identity,
        sequence: receipt.sequence,
        views: after_views.clone(),
        ..WorkspaceModel::default()
    };
    published_events(request, receipt, after_views, model)
}

/// Every message from the publisher, including an ownership read before a receipt.
pub(in crate::app) fn published_events(
    request: ModelRequest,
    receipt: EditReceipt,
    after_views: Vec<View>,
    model: WorkspaceModel,
) -> Vec<ModelUpdate> {
    published_events_with_conflict(request, receipt, after_views, model, None)
}

pub(in crate::app) fn published_events_with_conflict(
    request: ModelRequest,
    receipt: EditReceipt,
    after_views: Vec<View>,
    model: WorkspaceModel,
    conflict: Option<(View, u64)>,
) -> Vec<ModelUpdate> {
    let identity = receipt.identity;
    let guarded = match (request.edit.clone(), request.reopen.as_deref()) {
        (
            ModelEdit::ReopenProject {
                repository,
                name,
                kind,
            },
            Some(reopen),
        ) => Some(ReopenObservedProject {
            repository,
            name,
            kind,
            observed: reopen.observed_close,
        }),
        _ => None,
    };
    let mut ordinary = ClientRequest::ApplyWorkspaceEdit {
        edit: request.edit.clone(),
    };
    let capabilities = guarded.as_ref().map_or(Capabilities::default(), |_| {
        Capabilities::only(Capability::ReopenObservedProject)
    });
    let (mut client, server) = publisher_connection_with(capabilities, move |peer, proof| {
        if let Some(expected) = guarded {
            let (id, request) = read_observed_project_reopen(peer, proof);
            assert_eq!(request, expected);
            let reply = ReopenObservedProjectReply::from_receipt(receipt)
                .expect("the guarded reopen fixture names the canonical project");
            let response = NamedEnvelope::new(
                PROTOCOL_VERSION,
                id,
                proof.clone(),
                Capability::ReopenObservedProject,
                reply,
            )
            .unwrap();
            write_frame(peer, &response.wire()).unwrap();
        } else {
            let mut request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(request.request, ordinary);
            if let Some((view, sequence)) = conflict {
                let ClientRequest::ApplyWorkspaceEdit {
                    edit:
                        ModelEdit::ChangeView {
                            expected_revision, ..
                        },
                } = &mut ordinary
                else {
                    panic!("only a scoped write can conflict");
                };
                assert_ne!(*expected_revision, view.revision);
                *expected_revision = view.revision;
                publisher_reply(
                    peer,
                    proof,
                    request.request_id,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        "view revision changed",
                        true,
                    )),
                );
                reply_to_view_read(peer, proof, view, sequence);
                request = read_frame(peer).unwrap().unwrap();
                assert_eq!(request.request, ordinary);
            }
            publisher_reply(
                peer,
                proof,
                request.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceEdit(receipt),
                },
            );
        }
        for view in after_views {
            reply_to_view_read(peer, proof, view, model.sequence);
        }
        if let Some(read) = read_frame::<ClientEnvelope>(peer).unwrap() {
            assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
            publisher_reply(
                peer,
                proof,
                read.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceModel { model },
                },
            );
        }
    });
    let (updates, received) = async_channel::unbounded();
    let mut mirror = Mirror::for_model(&WorkspaceModel {
        identity,
        ..Default::default()
    });
    send_with_mirror(&mut client, &request, &updates, &mut mirror).unwrap();
    drop(client);
    server.join().unwrap();
    std::iter::from_fn(|| received.try_recv().ok()).collect()
}

/// The publisher's receipt for this window's own deletion of channel `id`.
pub(in crate::app) fn channel_deleted(model: &WorkspaceModel, id: ChannelId) -> ModelUpdate {
    let scope = Scope::Channel(id);
    let sequence = model.sequence + 1;
    let view = model.views.iter().find(|view| view.scope == scope);
    ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: model.identity,
            sequence,
            effects: EditEffects {
                removed_channels: vec![id],
                closed: view
                    .into_iter()
                    .flat_map(|view| &view.panes)
                    .map(|pane| pane.id)
                    .collect(),
                ..Default::default()
            },
        },
        edit: ModelEdit::DeleteChannel { id },
        views: ViewChanges {
            sequence,
            removed: view
                .map(|view| (scope, view.revision))
                .into_iter()
                .collect(),
            ..Default::default()
        },
    }
}

/// What the publisher tells the window when the daemon refuses `edit` for
/// good, saying `reason`.
pub(in crate::app) fn refused(edit: ModelEdit, reason: &str) -> Vec<ModelUpdate> {
    let expected = edit.clone();
    let reason = reason.to_owned();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit { edit: expected }
        );
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::StartupRecoveryHeld,
                reason,
                false,
            )),
        );
    });
    let (requests, receiver) = async_channel::unbounded();
    requests.try_send(edit.into()).unwrap();
    drop(requests);
    let mut pending = None;
    let (updates, received) = async_channel::unbounded();
    let _ = publish_with_client(&updates, &receiver, &mut pending, &mut client);
    drop(client);
    server.join().unwrap();
    assert!(pending.is_none(), "a refusal is not retried");
    std::iter::from_fn(|| received.try_recv().ok()).collect()
}

/// Sends a stale revision to the publisher. A moved source refuses the edit,
/// while a revision-only race retries the edit against the current view.
pub(in crate::app) fn conflicted_view(
    scope: Scope,
    operation: uuid::Uuid,
    change: Change,
    model: &WorkspaceModel,
    error: &str,
) -> ModelUpdate {
    let revision = model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .revision;
    publish_view_conflict(
        ModelEdit::ChangeView {
            scope,
            operation,
            change,
            expected_revision: revision.checked_sub(1).unwrap(),
        },
        model,
        error,
    )
}

pub(in crate::app) fn publish_view_conflict(
    edit: ModelEdit,
    model: &WorkspaceModel,
    error: &str,
) -> ModelUpdate {
    let ModelEdit::ChangeView {
        scope,
        operation,
        change,
        ..
    } = edit.clone()
    else {
        panic!("fixture requires a view edit");
    };
    let identity = model.identity;
    let sequence = model.sequence;
    let mut view = model
        .views
        .iter()
        .find(|view| view.scope == scope)
        .unwrap()
        .clone();
    if !matches!(
        &change,
        Change::Update { .. } | Change::UpdateTerminalSource { .. }
    ) {
        panic!("fixture requires a pane update");
    }
    let retry = !view.change_source_conflicts(&change);
    let expected = edit.clone();
    let error = error.to_owned();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit { edit: expected }
        );
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::ViewConflict,
                error,
                true,
            )),
        );
        reply_to_view_read(peer, proof, view.clone(), sequence);
        if retry {
            let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ApplyWorkspaceEdit {
                    edit: ModelEdit::ChangeView {
                        scope,
                        operation,
                        expected_revision: view.revision,
                        change: change.clone(),
                    },
                }
            );
            let changed = view.apply(&change).unwrap();
            let before = view.revision;
            let mut effects = EditEffects::default();
            let sequence = if changed {
                view.revision += 1;
                effects
                    .views
                    .push(crate::workspace_model::delta::ViewRevision {
                        scope: view.scope.clone(),
                        before: Some(before),
                        after: Some(view.revision),
                    });
                sequence + 1
            } else {
                sequence
            };
            publisher_reply(
                peer,
                proof,
                request.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceEdit(EditReceipt {
                        identity,
                        sequence,
                        effects,
                    }),
                },
            );
            if !changed {
                reply_to_view_read(peer, proof, view, sequence);
            }
        }
    });
    let (updates, received) = async_channel::unbounded();
    let mut mirror = Mirror::for_model(&WorkspaceModel {
        identity,
        ..Default::default()
    });
    send_with_mirror(&mut client, &edit.into(), &updates, &mut mirror).unwrap();
    drop(client);
    server.join().unwrap();
    let update = received.try_recv().unwrap();
    assert!(received.try_recv().is_err());
    update
}
