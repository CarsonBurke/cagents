use super::*;

use crate::terminal::ipc::{
    ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
    ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
};

fn receipt_response(model: WorkspaceModel) -> ServerResponse {
    ServerResponse::WorkspaceEdit(EditReceipt {
        identity: model.identity,
        sequence: model.sequence,
        effects: EditEffects {
            channels: model.channels,
            projects: model.projects,
            agents: model.agents,
            navigation_orders: model.navigation_orders,
            ..Default::default()
        },
    })
}

use super::test_server::{
    connected, connected_with_closed, observed, published, publisher_connection, publisher_reply,
    retitle,
};

#[test]
fn reopening_watch_requires_an_explicit_reply() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Watch {
        OlderDaemon,
        Reopening,
        WriterRecovered,
    }
    for watch in [Watch::OlderDaemon, Watch::Reopening, Watch::WriterRecovered] {
        let identity = uuid::Uuid::new_v4();
        let label = (crate::model::AgentId::new(), "Existing task".to_owned());
        let expected_label = label.clone();
        let (mut client, server) = publisher_connection(move |peer, proof| {
            let legacy: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(legacy.request, ClientRequest::WatchWorkspaceModel);
            publisher_reply(
                peer,
                proof,
                legacy.request_id,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::Internal,
                    crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE,
                    false,
                )),
            );
            let identity_request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                identity_request.request,
                ClientRequest::ReadWorkspaceMetadata {
                    query: crate::workspace_model::metadata::Query::Identity
                }
            );
            let message = if watch == Watch::OlderDaemon {
                "The replacement is reopening the shared workspace and its writers"
            } else {
                crate::workspace_model::REOPENING_WATCH_AVAILABLE
            };
            publisher_reply(
                peer,
                proof,
                identity_request.request_id,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::StoreBusy,
                    message,
                    true,
                )),
            );
            if watch == Watch::OlderDaemon {
                assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
                return;
            }
            let opted_in: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(opted_in.request, ClientRequest::WatchWorkspaceModel);
            if watch == Watch::WriterRecovered {
                publisher_reply(
                    peer,
                    proof,
                    opted_in.request_id,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE,
                        false,
                    )),
                );
                return;
            }
            let model = WorkspaceModel {
                identity,
                ..Default::default()
            };
            publisher_reply(
                peer,
                proof,
                opted_in.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceSnapshot {
                        model,
                        closed: vec![],
                    },
                },
            );
            let labels: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                labels.request,
                ClientRequest::ReadWorkspaceMetadata {
                    query: crate::workspace_model::metadata::Query::AgentLabels
                }
            );
            publisher_reply(
                peer,
                proof,
                labels.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(
                        crate::workspace_model::metadata::Reply::AgentLabels {
                            identity,
                            labels: vec![label],
                        },
                    ),
                },
            );
        });
        let (tx, rx) = async_channel::unbounded();
        let proof = client.proof().clone();
        let mut carry = None;
        let observed = WorkspaceObservation::start(&mut client, &tx, None, &mut carry).unwrap();
        assert_eq!(
            matches!(observed, Some(WorkspaceWatch::Reopening)),
            watch == Watch::Reopening
        );
        assert!(carry.is_none());
        drop(client);
        server.join().unwrap();
        if watch == Watch::Reopening {
            assert!(
                matches!(rx.try_recv().unwrap(), ModelUpdate::ConnectedReopening { model, proof: owner, .. } if model.identity == identity && owner == proof)
            );
            assert!(
                matches!(rx.try_recv().unwrap(), ModelUpdate::AgentLabels(labels) if labels == vec![expected_label])
            );
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn refused_seed_is_reported_to_the_window() {
    let seed = ModelRequest::from(ModelEdit::SeedView {
        scope: crate::workspace_model::views::Scope::Channel(ChannelId::new()),
        panes: vec![],
        closed: vec![],
    });
    let attempt = seed.seed_attempt.unwrap();
    let expected = seed.edit.clone();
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
                ProtocolErrorCode::InvalidRequest,
                "Fixture registry refused the saved panes",
                false,
            )),
        );
    });
    let (requests, receiver) = async_channel::unbounded();
    requests.try_send(seed).unwrap();
    let mut pending = None;
    drop(requests);
    let (updates, received) = async_channel::unbounded();
    let _ = publish_with_client(&updates, &receiver, &mut pending, &mut client);
    drop(client);
    server.join().unwrap();
    assert!(
        matches!(received.try_recv().unwrap(), ModelUpdate::SeedRefused { attempt: actual, error, .. }
        if actual == attempt && error == "Fixture registry refused the saved panes")
    );
    assert!(
        pending.is_none(),
        "a definitive refusal must not be replayed"
    );
}

#[test]
fn an_empty_presentation_receipt_reads_the_new_owner_only_if_the_source_lost_the_pane() {
    use crate::workspace_model::views::{Change, Pane, Scope, View};

    for (moved, prior_send, read_sequence) in [
        (false, false, 2),
        (true, false, 2),
        (true, true, 2),
        (true, false, 4),
    ] {
        let proves_move = moved && !prior_send && read_sequence == 2;
        let app = super::super::tests::context_inspector_test_app(true);
        let before = Pane::from_card(&app.durable.cards[0], None).unwrap();
        let mut desired = before.clone();
        desired.user_title = Some("New pane title".into());
        let scope = Scope::Channel(ChannelId::new());
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::Update {
                before: before.clone(),
                pane: desired.clone(),
            },
        };
        let identity = uuid::Uuid::new_v4();
        let expected = edit.clone();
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
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceEdit(EditReceipt {
                        identity,
                        sequence: 2,
                        effects: EditEffects::default(),
                    }),
                },
            );

            let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                read.request,
                ClientRequest::ReadWorkspaceView {
                    scope: scope.clone()
                }
            );
            let mut source = View::empty(scope);
            source.revision = 2;
            if moved {
                source.retired.push(before.id);
            } else {
                source.panes.push(desired);
            }
            publisher_reply(
                peer,
                proof,
                read.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceView {
                        view: Some(source.clone()),
                        sequence: read_sequence,
                    },
                },
            );
            if proves_move {
                let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(read.request, ClientRequest::ReadWorkspaceModel);
                let mut successor = View::empty(Scope::Channel(ChannelId::new()));
                successor.panes.push(before);
                publisher_reply(
                    peer,
                    proof,
                    read.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceModel {
                            model: WorkspaceModel {
                                identity,
                                sequence: 2,
                                views: vec![source, successor],
                                ..WorkspaceModel::default()
                            },
                        },
                    },
                );
            }
        });
        let (send_updates, updates) = async_channel::unbounded();
        let publication = ModelRequest {
            may_have_been_sent: prior_send,
            ..edit.clone().into()
        };
        send_with_mirror(
            &mut client,
            &publication,
            &send_updates,
            &mut Mirror::default(),
        )
        .unwrap();
        if proves_move {
            assert!(matches!(
                updates.try_recv().unwrap(),
                ModelUpdate::Read(model) if model.identity == identity && model.views.len() == 2
            ));
            assert!(matches!(
                updates.try_recv().unwrap(),
                ModelUpdate::MovedPresentationNoop { edit: committed, .. } if committed == edit
            ));
        } else {
            assert!(matches!(
                updates.try_recv().unwrap(),
                ModelUpdate::Committed { edit: committed, .. } if committed == edit
            ));
        }
        assert!(updates.try_recv().is_err());
        drop(client);
        server.join().unwrap();
    }
}

#[test]
fn pane_reorder_at_the_retry_limit_settles_or_survives_disconnect() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Change, Pane, Scope, View},
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum LastWrite {
        Refused,
        Committed,
        Disconnected,
    }
    for last_write in [
        LastWrite::Refused,
        LastWrite::Committed,
        LastWrite::Disconnected,
    ] {
        let (mut app, project, repository) = app_with_project();
        let first = app.workspace.focused().unwrap();
        let second = super::super::tests::terminal_card_state();
        let second_id = second.id;
        let channel = ChannelId::new();
        let scope = Scope::Channel(channel);
        let mut local_channel = local(channel, project, "Work", 1);
        local_channel.shared = true;
        local_channel.cards = vec![first, second_id];
        let first_pane = Pane::from_card(app.card_state(first).unwrap(), None).unwrap();
        let second_pane = Pane::from_card(&second, None).unwrap();
        let view = View {
            revision: 1,
            panes: vec![first_pane, second_pane],
            ..View::empty(scope.clone())
        };
        let mut model = registry(vec![shared(channel, &repository, "Work", 1)]);
        model.views.push(view.clone());
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(second);
        durable.channels.push(local_channel);
        durable.active_channel = Some(channel);
        durable.workspace_model_identity = Some(model.identity);
        app.workspace = Cagents::rebuild_workspace(&app.durable);
        app.cards.insert(second_id, CardRuntime::Loading);
        app.workspace_model = model.clone().into();
        app.shared_views
            .initialize(scope.clone(), view.panes.clone());

        let requests = intercept_publishes(&mut app);
        drop(app.reorder_pane(second_id, Some(first)));
        assert_eq!(
            app.workspace.order().collect::<Vec<_>>(),
            [second_id, first]
        );
        rename_channel(&mut app, channel, "Release work");
        let reorder = requests.try_recv_request().unwrap();
        let rename = requests.try_recv_request().unwrap();
        let ModelEdit::ChangeView { operation, .. } = reorder.edit else {
            panic!("moving a pane must publish a view edit")
        };
        assert_eq!(
            reorder.edit,
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: 1,
                operation,
                change: Change::Move {
                    id: second_id,
                    before: Some(first)
                },
            }
        );
        assert!(
            matches!(&rename.edit, ModelEdit::RetitleChannel { id, title }
            if *id == channel && title == "Release work")
        );
        assert!(requests.try_recv().is_err());

        let mut mirror = Mirror::for_model(&model);
        let identity = model.identity;
        let mut renamed_channel = model.channels[0].clone();
        renamed_channel.title = "Release work".into();
        let expected_rename = rename.edit.clone();
        let mut view = view;
        let (mut client, server) = publisher_connection(move |peer, proof| {
            for attempt in 0..=VIEW_CONFLICT_RETRIES {
                let write: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    write.request,
                    ClientRequest::ApplyWorkspaceEdit {
                        edit: ModelEdit::ChangeView {
                            scope: view.scope.clone(),
                            expected_revision: view.revision,
                            operation,
                            change: Change::Move {
                                id: second_id,
                                before: Some(first)
                            },
                        },
                    }
                );
                let last = attempt == VIEW_CONFLICT_RETRIES;
                if last && last_write == LastWrite::Disconnected {
                    peer.shutdown(std::net::Shutdown::Both).unwrap();
                    return;
                }
                let reply = if last && last_write == LastWrite::Committed {
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceEdit(EditReceipt {
                            identity,
                            sequence: view.revision + 1,
                            effects: EditEffects {
                                views: vec![ViewRevision {
                                    scope: view.scope.clone(),
                                    before: Some(view.revision),
                                    after: Some(view.revision + 1),
                                }],
                                ..Default::default()
                            },
                        }),
                    }
                } else {
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        "Changed view",
                        true,
                    ))
                };
                publisher_reply(peer, proof, write.request_id, reply);
                if last {
                    break;
                }
                let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    read.request,
                    ClientRequest::ReadWorkspaceView {
                        scope: view.scope.clone()
                    }
                );
                view.revision += 1;
                view.panes[0].title = format!("Peer title {}", view.revision);
                publisher_reply(
                    peer,
                    proof,
                    read.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceView {
                            view: Some(view.clone()),
                            sequence: view.revision,
                        },
                    },
                );
            }
            let Some(write): Option<ClientEnvelope> = read_frame(peer).unwrap() else {
                return;
            };
            assert_eq!(
                write.request,
                ClientRequest::ApplyWorkspaceEdit {
                    edit: expected_rename
                }
            );
            publisher_reply(
                peer,
                proof,
                write.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceEdit(EditReceipt {
                        identity,
                        sequence: view.revision + 2,
                        effects: channel_effect(renamed_channel),
                    }),
                },
            );
        });
        let original_reorder = reorder.edit.clone();
        let original_rename = rename.edit.clone();
        let (queued, requests) = async_channel::unbounded();
        queued.try_send(reorder).unwrap();
        queued.try_send(rename).unwrap();
        drop(queued);
        let (out, updates) = async_channel::unbounded();
        let mut pending = None;
        let result = publish_with_mirror(&out, &requests, &mut pending, &mut client, &mut mirror);
        drop(client);
        server.join().unwrap();
        if last_write == LastWrite::Disconnected {
            assert_eq!(
                result.unwrap_err(),
                ControlError::ConnectionClosed.to_string()
            );
            let (unsent, _) = pending.unwrap();
            assert_eq!(unsent.edit, original_reorder);
            assert!(unsent.may_have_been_sent);
            assert_eq!(requests.try_recv().unwrap().edit, original_rename);
            assert!(updates.is_empty());
            assert_eq!(app.shared_views.pending.len(), 1);
            continue;
        }
        assert_eq!(result.unwrap_err(), "the window stopped publishing");
        assert!(pending.is_none());

        let settled = updates.try_recv().unwrap();
        let exhausts = last_write == LastWrite::Refused;
        if exhausts {
            assert!(
                matches!(&settled, ModelUpdate::ViewRefused { scope: refused_scope, operation: refused, error }
                if *refused_scope == scope && *refused == operation && error == "Changed view")
            );
        } else {
            assert!(
                matches!(&settled, ModelUpdate::Committed { edit: ModelEdit::ChangeView { operation: committed, .. }, .. }
                if *committed == operation)
            );
        }
        drop(app.apply_workspace_model_update(settled));
        let order = if exhausts {
            [first, second_id]
        } else {
            [second_id, first]
        };
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
        assert!(app.shared_views.pending.is_empty());
        if exhausts {
            assert_eq!(
                app.status,
                Some(TransientNotice::warning(
                    Raised::Background,
                    super::super::shared_views::PANE_CHANGE_NOT_SAVED
                ))
            );
        }
        drop(app.apply_workspace_model_update(updates.try_recv().unwrap()));
        assert_eq!(
            app.workspace_model.channel(channel).unwrap().title,
            "Release work"
        );
        assert!(updates.try_recv().is_err());
    }
}

#[test]
fn successful_seed_publishes_its_attempt_with_the_scoped_delta_receipt() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Scope, View},
    };
    let scope = Scope::Channel(ChannelId::new());
    let seed = ModelRequest::from(ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![],
        closed: vec![],
    });
    let attempt = seed.seed_attempt.unwrap();
    let edit = seed.edit.clone();
    let expected_edit = edit.clone();
    let mut view = View::empty(scope.clone());
    view.revision = 1;
    let expected_view = view.clone();
    let identity = uuid::Uuid::new_v4();
    let receipt = EditReceipt {
        identity,
        sequence: 2,
        effects: EditEffects {
            views: vec![ViewRevision {
                scope: scope.clone(),
                before: None,
                after: Some(1),
            }],
            ..Default::default()
        },
    };
    let expected_receipt = receipt.clone();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: expected_edit
            }
        );
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Response {
                response: ServerResponse::WorkspaceEdit(receipt),
            },
        );
        let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(read.request, ClientRequest::ReadWorkspaceView { scope });
        publisher_reply(
            peer,
            proof,
            read.request_id,
            ServerMessage::Response {
                response: ServerResponse::WorkspaceView {
                    view: Some(view),
                    sequence: 2,
                },
            },
        );
    });
    let (queued, requests) = async_channel::unbounded();
    queued.try_send(seed).unwrap();
    drop(queued);
    let (updates, received) = async_channel::unbounded();
    let mut pending = None;
    assert_eq!(
        publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err(),
        "the window stopped publishing"
    );
    let ModelUpdate::SeedCommitted {
        attempt: actual,
        receipt,
        edit: actual_edit,
        views,
    } = received.try_recv().unwrap()
    else {
        panic!("a seed must retain its local attempt on the delta receipt")
    };
    assert_eq!(actual, attempt);
    assert_eq!(receipt, expected_receipt);
    assert_eq!(actual_edit, edit);
    assert_eq!(views.views, vec![expected_view]);
    assert!(received.try_recv().is_err());
    assert!(pending.is_none());
    drop(client);
    server.join().unwrap();
}

#[test]
fn seed_delta_receipts_fence_stale_attempts_and_only_current_receipts_admit() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Scope, View},
    };
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let card = app.durable.cards[0].id;
    let mut saved_channel = local(channel, project, "Release planning", 1);
    saved_channel.cards.push(card);
    saved_channel.focused = Some(card);
    Arc::make_mut(&mut app.durable).channels.push(saved_channel);
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    app.workspace_model =
        registry(vec![shared(channel, &repository, "Release planning", 1)]).into();
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(app.workspace_model.identity);
    let (queued, requests) = crate::app::workspace_model_sync::model_channel();
    app.workspace_model_tx = queued;
    app.publish_view_changes();
    let first = std::iter::from_fn(|| requests.try_recv().ok())
        .find(|request| matches!(&request.edit, ModelEdit::SeedView { scope: owner, .. } if owner == &scope))
        .unwrap();
    let stale = first.seed_attempt.unwrap();
    drop(app.apply_workspace_model_update(ModelUpdate::SeedRefused {
        scope: scope.clone(),
        attempt: stale,
        error: "The panes were refused".into(),
    }));
    app.retry_view_seeds();
    let current = app.shared_views.seed_attempts[&scope];
    assert_ne!(current, stale);
    assert!(app.has_refused_view_seeds());
    assert!(!app.can_retry_view_seeds());
    let mut view = View::empty(scope.clone());
    view.revision = 2;
    let ModelEdit::SeedView { panes, .. } = &first.edit else {
        unreachable!()
    };
    view.panes = panes.clone();
    let receipt = EditReceipt {
        identity: app.workspace_model.identity,
        sequence: 2,
        effects: EditEffects {
            views: vec![ViewRevision {
                scope: scope.clone(),
                before: None,
                after: Some(2),
            }],
            ..Default::default()
        },
    };
    let edit = first.edit;
    let views = ViewChanges {
        sequence: 2,
        views: vec![view.clone()],
        ..Default::default()
    };
    let before_model = app.workspace_model.clone();
    let before_attempts = app.shared_views.seed_attempts.clone();
    let before_failures = app.shared_views.seed_failures.clone();
    let (_, projection) = app.apply_workspace_model_update_projection(ModelUpdate::SeedCommitted {
        attempt: stale,
        receipt: receipt.clone(),
        edit: edit.clone(),
        views: views.clone(),
    });
    assert!(matches!(projection, Projection::Unchanged));
    assert_eq!(
        app.workspace_model, before_model,
        "a stale seed cannot install canonical rows"
    );
    assert_eq!(app.shared_views.seed_attempts, before_attempts);
    assert_eq!(app.shared_views.seed_failures, before_failures);
    // The observer can announce the same committed seed first, but only
    // the matching publisher receipt settles this window's held offer.
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: receipt.sequence,
        edit: edit.clone(),
        changes: EdgeChanges {
            identity: Some(receipt.identity),
            effects: receipt.effects.clone(),
            views: views.clone(),
        },
    }));
    assert_eq!(app.shared_views.seed_attempts[&scope], current);
    assert_eq!(app.shared_views.seed_failures, before_failures);
    assert!(!app.can_retry_view_seeds());
    drop(
        app.apply_workspace_model_update(ModelUpdate::SeedCommitted {
            attempt: current,
            receipt,
            edit,
            views,
        }),
    );
    assert!(!app.shared_views.seed_attempts.contains_key(&scope));
    assert!(!app.has_refused_view_seeds());
    assert!(app.workspace_model.views.contains(&view));
}

#[test]
fn invalid_receipt_reconnects_before_sending_later_edits() {
    let id = ChannelId::new();
    let title = ModelEdit::SuggestConversationTitle {
        id,
        card: CardId::new(),
        expected_revision: 1,
        title: "First prompt".into(),
        source: crate::model::ChannelTitleSource::Prompt,
    };
    let next = ModelEdit::RetitleChannel {
        id,
        title: "Manual name".into(),
    };
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: ModelEdit::SuggestConversationTitle { .. }
            }
        ));
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Title basis changed",
                false,
            )),
        );
        let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            read.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: ModelEdit::RetitleChannel { .. }
            }
        ));
        publisher_reply(
            peer,
            proof,
            read.request_id + 1,
            ServerMessage::Response {
                response: receipt_response(WorkspaceModel::default()),
            },
        );
        let later: Option<ClientEnvelope> = read_frame(peer).unwrap();
        assert!(
            later.is_none(),
            "a desynchronized connection must not carry another edit"
        );
    });
    let (updates, _received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    queued.send_blocking(title.into()).unwrap();
    queued.send_blocking(next.clone().into()).unwrap();
    drop(queued);
    let mut pending = None;
    let error = publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err();
    drop(client);
    server.join().unwrap();
    assert!(error.contains("does not match"), "{error}");
    assert!(
        pending
            .as_ref()
            .is_some_and(|(request, _)| request.edit == next),
        "only the edit with an unknown receipt may be retried"
    );
    assert!(requests.try_recv().is_err());
}

#[test]
fn transport_error_after_refusal_retries_only_the_pending_edit_on_reconnect() {
    let id = ChannelId::new();
    let title = ModelEdit::SuggestChannelTitle {
        id,
        title: "First prompt".into(),
        source: crate::model::ChannelTitleSource::Prompt,
    };
    let next = ModelEdit::RetitleChannel {
        id,
        title: "Manual name".into(),
    };
    let expected = next.clone();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit { edit: title }
        );
        publisher_reply(
            peer,
            proof,
            request.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "Title basis changed",
                false,
            )),
        );
        let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit { edit: expected }
        );
        peer.shutdown(std::net::Shutdown::Both).unwrap();
    });
    let (updates, received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    queued
        .send_blocking(
            ModelEdit::SuggestChannelTitle {
                id,
                title: "First prompt".into(),
                source: crate::model::ChannelTitleSource::Prompt,
            }
            .into(),
        )
        .unwrap();
    queued.send_blocking(next.clone().into()).unwrap();
    drop(queued);
    let mut pending = None;
    let error = publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err();
    drop(client);
    server.join().unwrap();
    assert_eq!(error, ControlError::ConnectionClosed.to_string());
    assert_eq!(
        pending.as_ref().map(|(request, _)| &request.edit),
        Some(&next)
    );
    assert!(received.is_empty());

    let expected = next.clone();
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
            ServerMessage::Response {
                response: receipt_response(WorkspaceModel::default()),
            },
        );
    });
    assert_eq!(
        publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err(),
        "the window stopped publishing",
    );
    drop(client);
    server.join().unwrap();
    assert!(pending.is_none());
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::Committed { .. }
    ));
    assert!(received.is_empty());
}

/// A rename made while the registry's disk is full is said once not to be
/// saved, is asked again as it was, and lands when there is room.
#[test]
fn a_change_a_full_disk_refused_is_kept_and_asked_again() {
    let rename = ModelEdit::RetitleChannel {
        id: ChannelId::new(),
        title: "Release checks".into(),
    };
    let (updates, received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    queued.send_blocking(rename.clone().into()).unwrap();
    drop(queued);
    let mut pending = None;
    for full in [true, true, false] {
        let expected = rename.clone();
        let (mut client, server) = publisher_connection(move |peer, proof| {
            let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ApplyWorkspaceEdit { edit: expected }
            );
            let answer = if full {
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::StoreBusy,
                    "database or disk is full",
                    true,
                ))
            } else {
                ServerMessage::Response {
                    response: receipt_response(WorkspaceModel::default()),
                }
            };
            publisher_reply(peer, proof, request.request_id, answer);
        });
        let error =
            publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err();
        drop(client);
        server.join().unwrap();
        assert_eq!(
            pending.as_ref().map(|(request, _)| &request.edit),
            full.then_some(&rename)
        );
        if full {
            assert_eq!(error, crate::terminal_ipc::DISK_FULL);
        }
    }
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::DiskFull(true)
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::Committed { .. }
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::DiskFull(false)
    ));
    assert!(received.is_empty());
}

#[test]
fn refused_titles_do_not_disconnect_or_block_later_model_edits() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    };
    let id = ChannelId::new();
    let titles = [
        ModelEdit::SuggestConversationTitle {
            id,
            card: CardId::new(),
            expected_revision: 1,
            title: "First prompt".into(),
            source: crate::model::ChannelTitleSource::Prompt,
        },
        ModelEdit::SuggestChannelTitle {
            id,
            title: "First prompt".into(),
            source: crate::model::ChannelTitleSource::Prompt,
        },
    ];
    let next = ModelEdit::RetitleChannel {
        id,
        title: "Manual name".into(),
    };
    let expected_next = next.clone();
    let expected_titles = titles.clone();
    let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: "refused-titles".into(),
            boot_id: "boot".into(),
            host_incarnation: "owner".into(),
        };
        let respond = |peer: &mut std::os::unix::net::UnixStream, request_id, message| {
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
        };
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        respond(
            &mut peer,
            hello.request_id,
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: proof.clone(),
                    resumed: vec![],
                },
            },
        );
        for title in expected_titles {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ApplyWorkspaceEdit {
                    edit: title.clone()
                }
            );
            respond(
                &mut peer,
                request.request_id,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::InvalidRequest,
                    "Title basis changed",
                    false,
                )),
            );
        }
        let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: expected_next
            }
        );
        respond(
            &mut peer,
            request.request_id,
            ServerMessage::Response {
                response: receipt_response(WorkspaceModel::default()),
            },
        );
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    let (updates, received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    for title in titles {
        queued.send_blocking(title.into()).unwrap();
    }
    queued.send_blocking(next.into()).unwrap();
    drop(queued);
    let mut pending = None;
    let error = publish_with_client(&updates, &requests, &mut pending, &mut client).unwrap_err();
    assert_eq!(
        error, "the window stopped publishing",
        "only draining the queue ends publication"
    );
    assert!(pending.is_none());
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::RestoreCanonicalTitle
    ));
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::Committed { .. }
    ));
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_pane_change_is_resent_only_while_the_daemon_still_remembers_it() {
    use crate::workspace_model::views::{Change, Scope};
    let first = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let change = ModelEdit::ChangeView {
        scope: Scope::Channel(ChannelId::new()),
        expected_revision: 4,
        operation: uuid::Uuid::new_v4(),
        change: Change::Remove { id: CardId::new() },
    };
    assert!(may_resend(&change, first, first));
    assert!(may_resend(&change, first, first + REPLAY_LIMIT));
    assert!(!may_resend(
        &change,
        first,
        first + REPLAY_LIMIT + Duration::from_secs(1)
    ));
    // A clock that went back cannot show the change is still young.
    assert!(!may_resend(&change, first, first - Duration::from_secs(1)));
    // The limit must leave the daemon days of margin for clock skew.
    assert!(
        crate::workspace_model::views::OPERATION_RETENTION >= REPLAY_LIMIT * 6,
        "the daemon must remember an operation well past its last resend"
    );
    // Other edits carry their own idempotency and are never dropped.
    let delete = ModelEdit::DeleteChannel {
        id: ChannelId::new(),
    };
    assert!(may_resend(&delete, first, first + REPLAY_LIMIT * 30));
}

#[test]
fn absent_channel_candidates_preserve_local_order_duplicates_and_shared_flags() {
    let project = ProjectId::new();
    let repository = PathBuf::from("/repo/.git");
    let mut locals = (0..2_046)
        .map(|index| {
            let mut channel = local(ChannelId::new(), project, "local", index);
            channel.shared = index % 2 == 0;
            let card = CardId::new();
            channel.cards.push(card);
            channel.focused = Some(card);
            channel
        })
        .collect::<Vec<_>>();
    let missing = locals[0].id;
    let present = locals[1].id;
    let skipped_adoption = locals[3].id;
    let mut incoming = locals
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 3 != 0)
        .rev()
        .map(|(_, channel)| shared(channel.id, &repository, "shared", channel.ordinal))
        .collect::<Vec<_>>();
    // Even a model row the caller skips while adopting is still present for
    // absence authority. The selector must consume the complete model list.
    incoming.push(shared(skipped_adoption, &repository, "skipped adoption", 0));
    incoming.push(incoming[0].clone());
    incoming.push(shared(ChannelId::new(), &repository, "not local", 1));
    let mut duplicate_missing = locals[0].clone();
    duplicate_missing.shared = false;
    duplicate_missing.title = "unshared duplicate".into();
    locals.insert(9, duplicate_missing);
    let mut duplicate_present = locals[2].clone();
    // After the insertion, original row1 is still at index1.
    duplicate_present.id = present;
    duplicate_present.shared = true;
    locals.push(duplicate_present);
    assert_eq!(locals.len(), 2_048);
    let before = locals.clone();

    // Independent old nested membership is the semantic oracle, not an
    // assertion about HashSet iteration or measured runtime.
    let expected = locals
        .iter()
        .filter(|local| !incoming.iter().any(|shared| shared.id == local.id))
        .map(|local| (local.id, local.shared))
        .collect::<Vec<_>>();
    let absent = channels_absent_from_model(&locals, &incoming);
    assert_eq!(absent, expected);
    assert_eq!(absent.len(), 682);
    assert_eq!(
        absent
            .iter()
            .copied()
            .filter(|(id, _)| *id == missing)
            .collect::<Vec<_>>(),
        [(missing, true), (missing, false)],
        "local duplicates retain order and their distinct retirement authority"
    );
    assert!(
        !absent
            .iter()
            .any(|(id, _)| *id == present || *id == skipped_adoption)
    );
    assert_eq!(locals, before, "titles, chats and focus are untouched");

    assert_eq!(
        channels_absent_from_model(&locals, &[]),
        locals
            .iter()
            .map(|local| (local.id, local.shared))
            .collect::<Vec<_>>()
    );
    let all_present = locals
        .iter()
        .rev()
        .map(|channel| shared(channel.id, &repository, "shared", channel.ordinal))
        .collect::<Vec<_>>();
    assert!(channels_absent_from_model(&locals, &all_present).is_empty());
}

#[test]
fn agent_and_rank_edges_carry_canonical_rows_without_full_reads() {
    for removed in [false, true] {
        let (_, mut agent, _, _) = managed_display_fixture();
        agent.name = Some("Refreshed managed agent".into());
        let agent_id = agent.id;
        let initial = if removed {
            vec![agent.clone()]
        } else {
            Vec::new()
        };
        let expected_agents = if removed {
            Vec::new()
        } else {
            vec![agent.clone()]
        };
        let channel = shared(ChannelId::new(), Path::new("/repo/.git"), "Original", 1);
        let mut titled = channel.clone();
        titled.title = "Manual title".into();
        let created = shared(ChannelId::new(), Path::new("/repo/.git"), "Other", 2);
        let expected_created = created.clone();
        let expected_initial = initial.clone();
        let (mut client, server) = publisher_connection(move |peer, proof| {
            let identity = uuid::Uuid::new_v4();
            let labels = |peer: &mut std::os::unix::net::UnixStream| {
                let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ReadWorkspaceMetadata {
                        query: crate::workspace_model::metadata::Query::AgentLabels,
                    },
                    "only the new agent's accepted labels need a metadata read"
                );
                publisher_reply(
                    peer,
                    proof,
                    request.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceMetadata(
                            crate::workspace_model::metadata::Reply::AgentLabels {
                                identity,
                                labels: vec![(agent_id, "reviewer · Review".into())],
                            },
                        ),
                    },
                );
            };
            let watch: ClientEnvelope = read_frame(peer).unwrap().unwrap();
            assert_eq!(watch.request, ClientRequest::WatchWorkspaceModel);
            publisher_reply(
                peer,
                proof,
                watch.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceSnapshot {
                        model: WorkspaceModel {
                            identity,
                            channels: vec![channel.clone()],
                            agents: initial,
                            ..Default::default()
                        },
                        closed: vec![],
                    },
                },
            );
            if removed {
                labels(peer);
            }
            let edits = [
                (
                    ModelEdit::RetitleChannel {
                        id: channel.id,
                        title: titled.title.clone(),
                    },
                    EditEffects {
                        channels: vec![titled],
                        // Re-observing an existing agent does not read its
                        // immutable labels a second time.
                        agents: if removed {
                            vec![agent.clone()]
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    },
                ),
                (
                    ModelEdit::AgentsChanged,
                    EditEffects {
                        agents: if removed { Vec::new() } else { vec![agent] },
                        removed_agents: if removed { vec![agent_id] } else { Vec::new() },
                        ..Default::default()
                    },
                ),
                (
                    ModelEdit::CreateChannel {
                        id: created.id,
                        repository: created.repository.clone(),
                        title: created.title.clone(),
                        title_source: created.title_source,
                        checkout: None,
                    },
                    EditEffects {
                        channels: vec![created],
                        ..Default::default()
                    },
                ),
            ];
            for (sequence, (edit, effects)) in (1..).zip(edits) {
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
                if sequence == 2 && !removed {
                    labels(peer);
                }
            }
            write_frame(
                peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: None,
                    proof: proof.clone(),
                    message: ServerMessage::HostShuttingDown,
                },
            )
            .unwrap();
            assert!(
                read_frame::<ClientEnvelope>(peer).unwrap().is_none(),
                "metadata deltas must not request another model or repeat known labels"
            );
        });
        let (tx, rx) = async_channel::unbounded();
        assert!(
            observe_with_client(
                Some(&tx),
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
        let updates: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(updates.len(), 5);
        let label_index = if removed { 0 } else { 2 };
        assert!(
            matches!(&updates[label_index], ModelUpdate::AgentLabels(labels)
            if labels == &vec![(agent_id, "reviewer · Review".into())])
        );
        assert!(
            if removed {
                matches!(&updates[label_index + 1], ModelUpdate::ConnectedClosed { model, .. }
                    if model.agents.iter().any(|agent| agent.id == agent_id))
            } else {
                matches!(&updates[label_index + 1], ModelUpdate::Changed { changes, .. }
                    if changes.effects.agents.iter().any(|agent| agent.id == agent_id))
            },
            "the label arrives before the initial inventory or delta that exposes its agent"
        );
        let updates: Vec<_> = updates
            .into_iter()
            .filter(|update| !matches!(update, ModelUpdate::AgentLabels(_)))
            .collect();
        assert_eq!(updates.len(), 4);
        assert!(
            matches!(&updates[0], ModelUpdate::ConnectedClosed { model, .. } if model.agents == expected_initial)
        );
        assert!(matches!(&updates[2], ModelUpdate::Changed { changes, .. }
            if changes.effects.agents == expected_agents
                && changes.effects.removed_agents == if removed { vec![agent_id] } else { Vec::new() }));
        assert!(matches!(&updates[3], ModelUpdate::Changed { changes, .. }
            if changes.effects.channels == [expected_created]));
    }
}

#[test]
fn a_view_edge_applies_to_the_held_view_and_reads_only_the_scope_it_cannot() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    use crate::workspace_model::{
        delta::{EditEffects, ViewRevision},
        views::{Change, Pane, Scope, View},
    };
    let pane = || Pane {
        id: crate::model::CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: crate::model::CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    };
    let view = |scope: &Scope, revision, panes| View {
        scope: scope.clone(),
        revision,
        panes,
        retired: vec![],
        chat_pane_successions: Vec::new(),
    };
    let edge = |scope: &Scope, change, before, after| {
        (
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: 0,
                operation: uuid::Uuid::new_v4(),
                change,
            },
            EditEffects {
                views: vec![ViewRevision {
                    scope: scope.clone(),
                    before,
                    after,
                }],
                ..Default::default()
            },
        )
    };
    let held = Scope::Channel(ChannelId::new());
    let seeded = Scope::Channel(ChannelId::new());
    let (first, second, third) = (pane(), pane(), pane());
    let initial = view(&held, 5, vec![first.clone()]);
    let inserted = view(&held, 9, vec![first.clone(), second.clone()]);
    // The daemon's view after an edit this window never saw an edge for.
    let missed = view(&held, 14, vec![second.clone(), third.clone()]);
    let created = view(&seeded, 15, vec![third.clone()]);
    let edges = [
        edge(
            &held,
            Change::Insert {
                pane: second.clone(),
                before: None,
            },
            Some(5),
            Some(9),
        ),
        edge(&held, Change::Remove { id: first.id }, Some(12), Some(14)),
        (
            ModelEdit::SeedView {
                scope: seeded.clone(),
                panes: vec![third.clone()],
                closed: vec![],
            },
            EditEffects {
                views: vec![ViewRevision {
                    scope: seeded.clone(),
                    before: None,
                    after: Some(15),
                }],
                ..Default::default()
            },
        ),
    ];
    let expected_edits = edges
        .iter()
        .map(|(edit, _)| edit.clone())
        .collect::<Vec<_>>();
    let reads = [None, Some(missed.clone()), Some(created.clone())];
    let watched = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        views: vec![initial],
        ..Default::default()
    };
    let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: "observer".into(),
            boot_id: "boot".into(),
            host_incarnation: "owner".into(),
        };
        let send = |peer: &mut std::os::unix::net::UnixStream, request_id, message| {
            write_frame(
                peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof: proof.clone(),
                    message,
                },
            )
            .unwrap()
        };
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        let connected = ServerResponse::Connected {
            proof: proof.clone(),
            resumed: vec![],
        };
        send(
            &mut peer,
            Some(hello.request_id),
            ServerMessage::Response {
                response: connected,
            },
        );
        let watch: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(watch.request, ClientRequest::WatchWorkspaceModel);
        send(
            &mut peer,
            Some(watch.request_id),
            ServerMessage::Response {
                response: ServerResponse::WorkspaceSnapshot {
                    model: watched,
                    closed: vec![],
                },
            },
        );
        for (sequence, ((edit, effects), read)) in (1..).zip(edges.into_iter().zip(reads)) {
            send(
                &mut peer,
                None,
                ServerMessage::WorkspaceModelEdited {
                    sequence,
                    edit,
                    effects: effects.clone(),
                },
            );
            let Some(view) = read else {
                continue;
            };
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ReadWorkspaceView {
                    scope: effects.views[0].scope.clone(),
                },
                "only the scope the edge does not determine is read"
            );
            send(
                &mut peer,
                Some(request.request_id),
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceView {
                        view: Some(view),
                        sequence,
                    },
                },
            );
        }
        send(&mut peer, None, ServerMessage::HostShuttingDown);
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    let (tx, rx) = async_channel::unbounded();
    assert!(
        observe_with_client(
            Some(&tx),
            None,
            &mut client,
            Duration::from_secs(1),
            None,
            None
        )
        .is_err()
    );
    server.join().unwrap();
    let updates = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
    assert!(matches!(&updates[0], ModelUpdate::ConnectedClosed { .. }));
    let changed = updates[1..]
        .iter()
        .map(|update| match update {
            ModelUpdate::Changed {
                sequence,
                edit,
                changes,
            } => (*sequence, edit.clone(), changes.views.clone()),
            other => panic!("every view edge installs its views, not {other:?}"),
        })
        .collect::<Vec<_>>();
    let installed = |sequence, views: Vec<crate::workspace_model::views::View>| ViewChanges {
        sequence,
        observed: if sequence > 1 {
            views
                .iter()
                .map(|view| (view.scope.clone(), sequence))
                .collect()
        } else {
            HashMap::new()
        },
        views,
        removed: vec![],
        absent: vec![],
    };
    assert_eq!(
        changed,
        vec![
            (1, expected_edits[0].clone(), installed(1, vec![inserted])),
            (2, expected_edits[1].clone(), installed(2, vec![missed])),
            (3, expected_edits[2].clone(), installed(3, vec![created])),
        ],
        "no edge reads the whole model"
    );
}

#[test]
fn create_publisher_keeps_the_canonical_rank_without_unrelated_views() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    };
    let id = ChannelId::new();
    let repository = PathBuf::from("/repo/.git");
    let mut model = registry(vec![shared(id, &repository, "Canonical title", 17)]);
    model.sequence = 42;
    model.projects.push(ModelProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 3,
    });
    let app = super::super::tests::context_inspector_test_app(true);
    model.views.push(crate::workspace_model::views::View {
        scope: crate::workspace_model::views::Scope::Channel(id),
        revision: 9,
        panes: vec![
            crate::workspace_model::views::Pane::from_card(&app.durable.cards[0], None).unwrap(),
        ],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
    let expected = model.clone();
    let edit = ModelEdit::CreateChannel {
        id,
        repository,
        title: "Requested title".into(),
        title_source: Default::default(),
        checkout: None,
    };
    let expected_edit = edit.clone();
    let (stream, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: "rank-response".into(),
            boot_id: "rank-boot".into(),
            host_incarnation: "rank-host".into(),
        };
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
        let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(
            request.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: expected_edit
            }
        );
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(request.request_id),
                proof,
                message: ServerMessage::Response {
                    response: receipt_response(model),
                },
            },
        )
        .unwrap();
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    let (sender, updates) = async_channel::unbounded();
    send(&mut client, edit, None, &sender).unwrap();
    let ModelUpdate::Committed { receipt, views, .. } = updates.try_recv().unwrap() else {
        panic!("a successful create forwards its canonical receipt")
    };
    assert_eq!(receipt.identity, expected.identity);
    assert_eq!(receipt.sequence, expected.sequence);
    assert_eq!(receipt.effects.channels, expected.channels);
    assert_eq!(receipt.effects.projects, expected.projects);
    assert!(
        views.is_empty(),
        "unrelated pane descriptors never reach the UI"
    );
    assert!(updates.try_recv().is_err());
    drop(client);
    server.join().unwrap();
}

#[test]
fn busy_title_publication_yields_after_three_original_attempts_to_the_next_edit() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    };
    let id = ChannelId::new();
    let title = ModelEdit::SuggestConversationTitle {
        id,
        card: crate::model::CardId::new(),
        expected_revision: 17,
        title: "Encryption review".into(),
        source: crate::model::ChannelTitleSource::Provider,
    };
    let manual = ModelEdit::RetitleChannel {
        id,
        title: "My project".into(),
    };
    let expected_title = title.clone();
    let expected_manual = manual.clone();
    let (client, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: "title-publisher".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        };
        let hello: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(hello.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            },
        )
        .unwrap();
        for _ in 0..3 {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            assert_eq!(
                request.request,
                ClientRequest::ApplyWorkspaceEdit {
                    edit: expected_title.clone()
                }
            );
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::QueueFull,
                        "Resident metadata is busy",
                        true,
                    )),
                },
            )
            .unwrap();
        }
        let next: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert_eq!(
            next.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: expected_manual
            }
        );
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(next.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: receipt_response(WorkspaceModel::default()),
                },
            },
        )
        .unwrap();
        assert!(
            read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none(),
            "No title replay after yielding"
        );
    });
    let mut client = ControlClient::from_stream(client).unwrap();
    let (sender, updates) = async_channel::unbounded();
    send(&mut client, title.clone(), None, &sender).unwrap();
    assert!(matches!(
        updates.try_recv().unwrap(),
        ModelUpdate::RestoreCanonicalTitle
    ));
    assert!(
        matches!(updates.try_recv().unwrap(), ModelUpdate::TitleDeferred(edit) if edit == title)
    );
    send(&mut client, manual, None, &sender).unwrap();
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_source_conflict_drains_the_stale_request_without_an_applied_receipt() {
    use crate::terminal::ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    };
    use crate::workspace_model::views::{Change, Pane, Scope, View};
    use std::os::unix::net::UnixStream;
    let app = super::super::tests::context_inspector_test_app(true);
    let before = Pane::from_card(&app.durable.cards[0], None).unwrap();
    let scope = Scope::Channel(ChannelId::new());
    let mut desired = before.clone();
    desired.pending_terminal_start = true;
    desired.title = "Captured title".into();
    let stale = uuid::Uuid::new_v4();
    let next = uuid::Uuid::new_v4();
    let change = Change::Update {
        before: before.clone(),
        pane: desired,
    };
    let mut current = before;
    current.scope = Some("/changed-source".into());
    let model = WorkspaceModel {
        views: vec![View {
            scope: scope.clone(),
            revision: 2,
            panes: vec![current.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        }],
        ..WorkspaceModel::default()
    };
    let mut presentation = current.clone();
    presentation.title = "Independent next request".into();
    let next_edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 2,
        operation: next,
        change: Change::Update {
            before: current,
            pane: presentation,
        },
    };
    let first_edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 1,
        operation: stale,
        change: change.clone(),
    };
    let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
    server_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let expected_model = model.clone();
    let server = std::thread::spawn(move || {
        let proof = crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("conflict-fixture"),
            boot_id: crate::model::BootId::new("conflict-boot"),
            host_incarnation: crate::model::HostIncarnation::new("conflict-host"),
        };
        let envelope = |request_id, message| ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(request_id),
            proof: proof.clone(),
            message,
        };
        let connect: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(connect.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut server_stream,
            &envelope(
                connect.request_id,
                ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof: proof.clone(),
                        resumed: vec![],
                    },
                },
            ),
        )
        .unwrap();
        let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(edit.request, ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::ChangeView { operation, .. } } if operation == stale));
        write_frame(
            &mut server_stream,
            &envelope(
                edit.request_id,
                ServerMessage::Error(ProtocolError::new(
                    ProtocolErrorCode::ViewConflict,
                    "The pane source changed",
                    true,
                )),
            ),
        )
        .unwrap();
        let read: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert_eq!(
            read.request,
            ClientRequest::ReadWorkspaceView {
                scope: model.views[0].scope.clone()
            }
        );
        write_frame(
            &mut server_stream,
            &envelope(
                read.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceView {
                        view: Some(model.views[0].clone()),
                        sequence: 2,
                    },
                },
            ),
        )
        .unwrap();
        // A revision-only retry would repeat stale here and fail. The
        // publisher must instead be free to admit the next independent edit.
        let edit: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
        assert!(matches!(edit.request, ClientRequest::ApplyWorkspaceEdit {
            edit: ModelEdit::ChangeView { operation, .. } } if operation == next));
        write_frame(
            &mut server_stream,
            &envelope(
                edit.request_id,
                ServerMessage::Response {
                    response: ServerResponse::WorkspaceEdit(EditReceipt {
                        identity: model.identity,
                        sequence: 3,
                        effects: EditEffects {
                            views: vec![crate::workspace_model::delta::ViewRevision {
                                scope: model.views[0].scope.clone(),
                                before: Some(2),
                                after: Some(3),
                            }],
                            ..Default::default()
                        },
                    }),
                },
            ),
        )
        .unwrap();
        assert!(
            read_frame::<ClientEnvelope>(&mut server_stream)
                .unwrap()
                .is_none()
        );
    });
    let mut client = ControlClient::from_stream(client_stream).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let mut mirror = Mirror::default();
    send_with_mirror(&mut client, &first_edit.into(), &tx, &mut mirror).unwrap();
    assert!(
        matches!(rx.try_recv().unwrap(), ModelUpdate::ScopeConflicted {
        operation, change: actual, views, ..
    } if operation == stale && actual == change && views.views == expected_model.views)
    );
    assert!(
        rx.try_recv().is_err(),
        "a refused source edit has no commit receipt"
    );
    send_with_mirror(&mut client, &next_edit.into(), &tx, &mut mirror).unwrap();
    assert!(matches!(rx.try_recv().unwrap(), ModelUpdate::Committed {
        edit: ModelEdit::ChangeView { operation, .. }, ..
    } if operation == next));
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_definitive_worker_refusal_does_not_replay_or_block_the_next_edit() {
    use crate::terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolError, ProtocolErrorCode,
        ServerEnvelope, ServerMessage, ServerResponse, read_frame, write_frame,
    };
    use crate::workspace_model::views::{Change, Pane, Scope, TerminalRemovalBasis, View};
    use std::os::unix::net::UnixStream;
    let app = super::super::tests::context_inspector_test_app(true);
    let mut before = Pane::from_card(&app.durable.cards[0], None).unwrap();
    before.kind = CardKind::Terminal(fresh_terminal_session(
        LaunchRecipe::shell("/fixture".into()).unwrap(),
    ));
    let proof = HostSessionProof {
        host_session_id: "fixture".into(),
        boot_id: "boot".into(),
        host_incarnation: "host".into(),
    };
    let scope = Scope::Channel(ChannelId::new());
    let change = Change::UpdateTerminalSource {
        before: before.clone(),
        pane: before.clone(),
        worker: TerminalRemovalBasis::Worker {
            owner: proof.clone(),
            instance: uuid::Uuid::new_v4(),
        },
    };
    let first = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 1,
        operation: uuid::Uuid::new_v4(),
        change: change.clone(),
    };
    let next = ModelEdit::OpenProject {
        repository: "/fixture/next".into(),
        name: "Next".into(),
        kind: Default::default(),
    };
    let identity = uuid::Uuid::new_v4();
    let view = View {
        scope: scope.clone(),
        revision: 2,
        panes: vec![before],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    };
    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let expected_first = first.clone();
    let expected_next = next.clone();
    let server = std::thread::spawn(move || {
        for step in 0..4 {
            let request: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
            let message = match step {
                0 => {
                    assert!(matches!(request.request, ClientRequest::Connect { .. }));
                    ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: vec![],
                        },
                    }
                }
                1 => {
                    assert!(
                        matches!(request.request, ClientRequest::ApplyWorkspaceEdit { edit } if edit == expected_first)
                    );
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::InvalidRequest,
                        crate::workspace_model::views::REMOVAL_SOURCE_CONFLICT,
                        false,
                    ))
                }
                2 => {
                    assert!(matches!(
                        request.request,
                        ClientRequest::ReadWorkspaceView { .. }
                    ));
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceView {
                            view: Some(view.clone()),
                            sequence: 2,
                        },
                    }
                }
                _ => {
                    assert!(
                        matches!(request.request, ClientRequest::ApplyWorkspaceEdit { edit } if edit == expected_next)
                    );
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceEdit(EditReceipt {
                            identity,
                            sequence: 3,
                            effects: Default::default(),
                        }),
                    }
                }
            };
            write_frame(
                &mut peer,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message,
                },
            )
            .unwrap();
        }
        assert!(read_frame::<ClientEnvelope>(&mut peer).unwrap().is_none());
    });
    let mut client = ControlClient::from_stream(stream).unwrap();
    let (out, updates) = async_channel::unbounded();
    let (input, requests) = async_channel::unbounded::<ModelRequest>();
    input.send_blocking(first.into()).unwrap();
    input.send_blocking(next.clone().into()).unwrap();
    drop(input);
    let mut pending = None;
    assert!(publish_with_client(&out, &requests, &mut pending, &mut client).is_err());
    assert!(pending.is_none(), "neither request remains to replay");
    assert!(
        matches!(updates.try_recv().unwrap(), ModelUpdate::ScopeConflicted { change: denied, .. } if denied == change)
    );
    assert!(
        matches!(updates.try_recv().unwrap(), ModelUpdate::Committed { edit, .. } if edit == next)
    );
    assert!(updates.try_recv().is_err());
    drop(client);
    server.join().unwrap();
}

#[test]
fn device_project_metadata_creates_durable_sidebar_without_local_filesystem() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let storage = tempfile::tempdir().unwrap();
    let database = storage.path().join("state.sqlite3");
    let boot = crate::model::BootId::new("device-adoption");
    let (session, _) = crate::session::SessionRuntime::open(&database, boot.clone()).unwrap();
    app.session = Some(session);
    let focus = app.workspace.focused();
    let active = app.durable.active_channel;
    let cards = app.durable.cards.clone();
    let repository = PathBuf::from(format!(
        "/device-only/{}/repository/.git",
        uuid::Uuid::new_v4()
    ));
    assert!(
        !repository.exists(),
        "fixture must be absent on the displaying host"
    );
    let metadata = ModelProject {
        repository: repository.clone(),
        name: "Device repository".into(),
        kind: ProjectKind::Git,
        ordinal: 1,
    };
    assert!(matches!(
        app.adopt_device_project(&metadata),
        Adoption::Opening(_)
    ));
    let row = app
        .sidebar_model
        .projects
        .iter()
        .find(|row| row.repository == repository)
        .unwrap();
    let id = row.id;
    assert_eq!(row.name, metadata.name);
    let channel = shared(ChannelId::new(), &repository, "Remote work", 0);
    assert!(matches!(
        app.adopt_shared_channel(&channel, Some(&metadata)),
        Adoption::Applied
    ));
    assert!(
        app.durable
            .channels
            .iter()
            .any(|local| local.id == channel.id && local.project_id == id)
    );
    assert!(matches!(
        app.adopt_device_project(&metadata),
        Adoption::Retained
    ));
    assert_eq!(
        app.sidebar_model
            .projects
            .iter()
            .filter(|project| project.id == id)
            .count(),
        1
    );
    assert_eq!(app.workspace.focused(), focus);
    assert_eq!(app.durable.active_channel, active);
    assert_eq!(app.durable.cards, cards);
    let mut session = app.session.take().unwrap();
    session.shutdown();
    assert_eq!(session.last_error(), None);
    let (mut restored, _) = crate::session::SessionRuntime::open(&database, boot).unwrap();
    let (projects, _) = restored.take_catalog();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].id, id);
    assert_eq!(projects[0].repository, repository);
    assert_eq!(projects[0].name, metadata.name);
    assert_eq!(projects[0].kind, ProjectKind::Git);
    assert!(projects[0].existence.is_open());
    restored.shutdown();
    app.project_ui.closed.insert(repository.clone());
    app.sidebar_model.projects.retain(|row| row.id != id);
    assert!(matches!(
        app.adopt_device_project(&metadata),
        Adoption::Retained
    ));
    assert!(
        app.sidebar_model
            .projects
            .iter()
            .all(|row| row.repository != repository)
    );
}

#[test]
fn worktree_execution_adopts_into_exact_strip_without_a_channel_or_focus_change() {
    use crate::agent_execution::{Agent, Origin, Placement, Spec, Surface, Target};
    let (mut app, _, repository) = app_with_project();
    let path = PathBuf::from("/repo");
    app.active_workspace = Some(path.clone());
    Arc::make_mut(&mut app.durable).active_channel = None;
    let focus = app.workspace.focused();
    let console = TerminalSession {
        id: TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: LaunchRecipe {
            program: "claude".into(),
            arguments: vec![],
            working_directory: "/repo/nested".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("placement-test"),
            boot_id: crate::model::BootId::new("placement-test"),
            host_incarnation: crate::model::HostIncarnation::new("placement-test"),
        },
    };
    let placement = Placement::Worktree {
        repository: repository.clone(),
        path: path.clone(),
    };
    let agent = Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository,
                directory: "/repo/nested".into(),
                placement: Some(placement.clone()),
            },
            surface: Surface::Terminal,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement,
        session: None,
        console: Some(console),
        created_ms: 0,
        closed: false,
    };
    let card = CardId::from_uuid(agent.id.as_uuid());
    let channels = app.durable.channels.clone();
    let deletion = app.project_ui.begin_deleting(path.clone());
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_none());
    drop(app.update(Message::ProjectUi(
        crate::app::project_ui::Action::Deleted {
            capture: Box::new(app.capture_worktree_removal(&deletion)),
            target: deletion,
            result: Err(crate::app::worktree_deletion::Failure::retry(
                "fixture deletion refused",
            )),
        },
    )));
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_some());
    assert_eq!(app.durable.channels, channels);
    assert_eq!(app.workspace.focused(), focus);
    assert!(app.workspace.cards().iter().any(|pane| pane.id == card));
    assert_eq!(app.durable.card_scopes.get(&card), Some(&path));
    assert_eq!(app.worktree_owners.get(&card), Some(&path));
    assert!(
        app.adopt_execution_agent(&agent).is_none(),
        "replayed model does not mount twice"
    );
}

#[test]
fn first_model_read_uses_moved_native_pane_instead_of_stale_managed_placement() {
    use crate::agent::Provider;
    use crate::agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target};
    let (mut app, project, repository) = app_with_project();
    let active = ChannelId::new();
    let target = ChannelId::new();
    let focus = app.workspace.focused();
    let mailbox_project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        mailbox_project,
        RepositoryId::new(),
        "Mailbox".into(),
        "/other-project".into(),
        Vec::new(),
        Vec::new(),
    ));
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .push(local(active, mailbox_project, "Active", 0));
    durable
        .channels
        .push(local(target, project, "Execution", 1));
    durable.active_channel = Some(active);
    let session = crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        proof: Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("execution-host"),
            boot_id: crate::model::BootId::new("execution-boot"),
            host_incarnation: crate::model::HostIncarnation::new("execution-incarnation"),
        }),
        terminal: None,
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/repo/worktree"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    };
    let agent = Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: Origin::User,
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository,
                directory: PathBuf::from("/repo/worktree"),
                placement: Some(crate::agent_execution::Placement::Channel(target)),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: crate::agent_execution::Placement::Channel(target),
        session: Some(HostedSession::Chat(session.clone())),
        console: None,
        created_ms: 0,
        closed: false,
    };
    let card = CardId::from_uuid(agent.id.as_uuid());
    let mut model = registry(vec![
        shared(active, &agent.spec.target.repository, "Mailbox", 0),
        shared(target, &agent.spec.target.repository, "Original", 1),
    ]);
    // Display membership is independent of execution ownership: legacy
    // protocol-77 transfers could place a cagents actor in another project.
    model.channels[0].repository = "/other-project".into();
    model.projects = vec![
        ModelProject {
            repository: agent.spec.target.repository.clone(),
            name: "Execution".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        },
        ModelProject {
            repository: "/other-project".into(),
            name: "Mailbox".into(),
            kind: ProjectKind::Git,
            ordinal: 1,
        },
    ];
    model.agents.push(agent.clone());
    model.views.push(crate::workspace_model::views::View {
        scope: crate::workspace_model::views::Scope::Channel(active),
        revision: 2,
        panes: vec![crate::workspace_model::views::Pane {
            id: card,
            title: "Mailbox lead".into(),
            user_title: Some("Mailbox lead".into()),
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            kind: CardKind::Chat(session.clone()),
            scope: Some(agent.spec.target.directory.clone()),
        }],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    });
    model.views.push(crate::workspace_model::views::View {
        scope: agent.placement.clone(),
        revision: 2,
        panes: vec![],
        retired: vec![card],
        chat_pane_successions: Vec::new(),
    });
    assert!(app.workspace_model.views.is_empty());
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Mailbox lead".into());
    app.workspace_model = model.into();
    let settings = tempfile::tempdir().unwrap();
    app.settings_path = Some(settings.path().join("settings.toml"));
    app.settings_write_blocked = false;
    let saved = app.settings_persistence.save_generation;
    drop(app.reconcile_workspace_model());
    assert!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == active)
            .unwrap()
            .cards
            .contains(&card)
    );
    // The adopted pane's name is saved with the window's settings, or the
    // next start would read it back missing and migrate the view (#3032).
    assert_eq!(
        app.chrome_ui.user_titles.get(&card).map(String::as_str),
        Some("Mailbox lead")
    );
    assert!(app.settings_persistence.save_generation > saved);
    assert!(
        !app.durable
            .channels
            .iter()
            .find(|channel| channel.id == target)
            .unwrap()
            .cards
            .contains(&card)
    );
    assert_eq!(
        app.durable.card_scopes.get(&card),
        Some(&agent.spec.target.directory)
    );
    assert_eq!(
        app.workspace_model.agents[0], agent,
        "display adoption must not rewrite execution authority"
    );
    assert!(app.chat_start_pending(card));
    assert_eq!(app.workspace.focused(), focus);
    assert!(
        matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(current) if current == &session)
    );
    // Open Session in automation history must select this same display,
    // even when its retained agent record still names the original target.
    use crate::automation_ui::{Action, Effect};
    use crate::automations::{
        Definition, Firing, FiringState, RunDetail, Schedule, SchedulePattern, SessionMode,
        Trigger, When,
    };
    let automation = uuid::Uuid::new_v4();
    let mut automated = agent.clone();
    automated.origin = Origin::Automation { id: automation };
    let detail = RunDetail {
        chat_detached: false,
        prompt: None,
        definition: Definition {
            name: "Mailbox".into(),
            prompt: "Review".into(),
            agent: automated.spec.clone(),
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Weekly {
                    weekday: 1,
                    hour: 9,
                    minute: 0,
                },
                timezone: "UTC".into(),
            }),
            visibility: None,
            session_mode: SessionMode::Reuse,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
            builtin: None,
        },
        firing: Firing {
            id: uuid::Uuid::new_v4(),
            automation,
            name: "Mailbox".into(),
            revision: 1,
            trigger: Trigger::Manual {
                request: uuid::Uuid::new_v4(),
            },
            state: FiringState::Running,
            release_pending: false,
            cancel_requested: false,
            created_ms: 0,
            started_ms: Some(0),
            finished_ms: None,
            agent: Some(automated.id),
            run: None,
            skip: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            diagnostic: None,
        },
        agent: Some(automated),
        run: None,
    };
    drop(app.navigate_to_channel(target));
    assert_eq!(app.durable.active_channel, Some(target));
    app.workspace.resize_viewport(1_500.0);
    drop(app.open_utility_card(CardKind::Automations));
    let automation_card = app.utility_card(&CardKind::Automations).unwrap();
    assert_eq!(app.workspace.focused(), Some(automation_card));
    let Some(Effect::Request { sequence, .. }) =
        app.automation_ui.update(Action::Run(detail.firing.id))
    else {
        panic!("run request expected")
    };
    app.automation_ui.update(Action::Received {
        sequence,
        result: Arc::new(Ok(crate::automations::Response::Detail(Box::new(
            detail.clone(),
        )))),
    });
    let open_from = (automation_card, app.workspace_view_generation);
    let Some(Effect::Request { sequence, .. }) = app.automation_ui.update(Action::OpenSession)
    else {
        panic!("open request expected")
    };
    // The Open agent button still holds focus when the receipt arrives.
    drop(app.update(Message::AutomationReceived {
        sequence,
        result: Arc::new(Ok(crate::automations::Response::Detail(Box::new(detail)))),
        receipt_source: None,
        open_from: Some(open_from),
    }));
    assert_eq!(
        app.durable.active_channel,
        Some(active),
        "history opens the actual moved pane, not the stale launch channel"
    );
}

#[test]
fn model_read_publishes_new_managed_chat_before_initialized_view_projection() {
    use crate::agent::Provider;
    use crate::agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target};
    use crate::workspace_model::views::{Change, Scope, View};
    for (active_target, retired, blocked_before, metadata_edge) in [
        (true, false, false, 0),
        (false, false, false, 0),
        (true, true, false, 0),
        (true, false, true, 0),
        (true, false, false, 1),
        (true, false, false, 2),
        (true, false, false, 3),
        (true, false, false, 4),
        (true, false, false, 5),
        (true, false, false, 6),
        (true, false, false, 7),
    ] {
        let existing_primary = metadata_edge != 0;
        let (mut app, project, repository) = app_with_project();
        let active = ChannelId::new();
        let target = if active_target {
            active
        } else {
            ChannelId::new()
        };
        let durable = Arc::make_mut(&mut app.durable);
        durable.channels.push(local(active, project, "Active", 0));
        if target != active {
            durable
                .channels
                .push(local(target, project, "Execution", 1));
        }
        durable.active_channel = Some(active);
        let session = crate::chat::Session {
            native_continuity: Default::default(),
            id: TerminalId::new(),
            proof: Some(crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("execution-host"),
                boot_id: crate::model::BootId::new("execution-boot"),
                host_incarnation: crate::model::HostIncarnation::new("execution-incarnation"),
            }),
            terminal: None,
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: PathBuf::from("/repo/worktree"),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        let agent = Agent {
            name: None,
            id: crate::model::AgentId::new(),
            origin: Origin::User,
            spec: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository,
                    directory: PathBuf::from("/repo/worktree"),
                    placement: Some(crate::agent_execution::Placement::Channel(target)),
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: crate::agent_execution::Placement::Channel(target),
            session: Some(HostedSession::Chat(session.clone())),
            console: None,
            created_ms: 0,
            closed: false,
        };
        app.chrome_ui
            .agent_labels
            .insert(agent.id, "Agent task".into());
        let card = CardId::from_uuid(agent.id.as_uuid());
        let scope = Scope::Channel(target);
        let mut channels = vec![shared(active, &agent.spec.target.repository, "Active", 0)];
        if target != active {
            channels.push(shared(
                target,
                &agent.spec.target.repository,
                "Execution",
                1,
            ));
        }
        let mut model = registry(channels);
        if existing_primary {
            model
                .channels
                .iter_mut()
                .find(|channel| channel.id == target)
                .unwrap()
                .title_source = crate::model::ChannelTitleSource::Prompt;
        }
        let mut view = View::empty(scope.clone());
        view.revision = 17;
        if retired {
            view.retired.push(card);
        }
        model.views.push(view);
        if existing_primary {
            app.active_workspace = Some(PathBuf::from("/repo"));
        }
        app.workspace.resize_viewport(1000.0);
        let primary = existing_primary.then(|| {
            let mut primary = agent.clone();
            primary.id = crate::model::AgentId::new();
            let mut primary_session = session.clone();
            primary_session.id = TerminalId::new();
            primary.session = Some(HostedSession::Chat(primary_session.clone()));
            let id = CardId::from_uuid(primary.id.as_uuid());
            model.views[0]
                .panes
                .push(crate::workspace_model::views::Pane {
                    id,
                    title: "Existing primary".into(),
                    user_title: Some("Existing primary".into()),
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    kind: CardKind::Chat(primary_session),
                    scope: Some(primary.spec.target.directory.clone()),
                });
            app.chrome_ui
                .agent_labels
                .insert(primary.id, "Existing primary".into());
            model.agents.push(primary);
            id
        });
        Arc::make_mut(&mut app.durable).workspace_model_identity = Some(model.identity);
        app.workspace_model = model.clone().into();
        let (tx, rx) = test_model_channel();
        app.workspace_model_tx = tx;
        // This view already exists and its real seed acknowledgement has
        // completed before the daemon announces the new live Agent.
        app.acknowledge_view_edit(scope.clone(), None);
        if let Some(primary) = primary {
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![primary]);
            assert_eq!(app.workspace.focused(), Some(primary));
        }
        while rx.try_recv().is_ok() {}
        let mut conflict = None;
        if blocked_before {
            let mut conflict_agent = agent.clone();
            conflict_agent.id = crate::model::AgentId::new();
            conflict_agent.origin = Origin::Automation {
                id: uuid::Uuid::new_v4(),
            };
            let mut foreign_session = session.clone();
            foreign_session.id = TerminalId::new();
            let id = CardId::from_uuid(conflict_agent.id.as_uuid());
            model.views[0]
                .panes
                .push(crate::workspace_model::views::Pane {
                    id,
                    title: "Conflicting saved descriptor".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.72,
                    kind: CardKind::Chat(foreign_session),
                    scope: Some(agent.spec.target.directory.clone()),
                });
            model.agents.push(conflict_agent);
            model.sequence += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
            assert!(app.shared_views.quarantined.contains(&id));
            assert!(
                !app.shared_views.blocked.contains(&scope),
                "a stale sibling is fenced alone, not with its whole scope"
            );
            assert!(app.card_state(id).is_none());
            while rx.try_recv().is_ok() {}
            conflict = Some(id);
        }
        // A fresh actor is admitted beside any fenced sibling.
        model.agents.push(agent.clone());
        model.sequence += 1;
        let focus = app.workspace.focused();
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        let edits = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        if let Some(conflict) = conflict {
            assert!(app.card_state(conflict).is_none());
            assert!(
                !edits.iter().any(|edit| matches!(edit,
                    ModelEdit::ChangeView { change, .. } if change_mentions(change, conflict))),
                "the fenced pane is neither published, moved nor removed"
            );
        }
        let inserts = edits
            .iter()
            .filter_map(|edit| match edit {
                ModelEdit::ChangeView {
                    scope: actual,
                    operation,
                    expected_revision,
                    change: Change::Insert { pane, before },
                } if pane.id == card => Some((actual, operation, expected_revision, pane, before)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if retired {
            assert!(
                inserts.is_empty(),
                "authoritative retirement grants no new publication"
            );
            assert!(app.card_state(card).is_none());
            continue;
        }
        assert_eq!(
            inserts.len(),
            1,
            "exact first adoption must publish once before passive removal"
        );
        let (actual, operation, revision, pane, before) = inserts[0];
        assert_eq!(actual, &scope);
        assert_eq!(*revision, 17);
        assert_eq!(*before, None);
        assert!(matches!(&pane.kind, CardKind::Chat(actual) if actual == &session));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == target)
                .unwrap()
                .cards
                .contains(&card)
        );
        assert!(
            app.chat_start_pending(card),
            "unpolled real attachment Task remains Starting, not detached"
        );
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
        assert_eq!(app.workspace_model.agents.last(), Some(&agent));
        if !active_target || existing_primary {
            assert_eq!(app.workspace.focused(), focus);
        }
        if let Some(primary) = primary {
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                vec![primary, card]
            );
        }
        // Repeated daemon snapshots preserve the exact pending Insert,
        // rather than re-issuing it or treating the old empty view as close.
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|edit|
            matches!(edit, ModelEdit::ChangeView { change: Change::Insert { pane, .. }, .. } if pane.id == card)));
        let change = Change::Insert {
            pane: pane.clone(),
            before: None,
        };
        model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap()
            .apply(&change)
            .unwrap();
        model.sequence += 1;
        model
            .views
            .iter_mut()
            .find(|view| view.scope == scope)
            .unwrap()
            .revision += 1;
        let edge = existing_primary.then(|| match metadata_edge {
            1 => ModelEdit::AgentsChanged,
            2 => ModelEdit::RetitleChannel {
                id: target,
                title: "New manual title".into(),
            },
            3 => ModelEdit::SuggestChannelTitle {
                id: target,
                title: "New provider title".into(),
                source: crate::model::ChannelTitleSource::Provider,
            },
            4 => ModelEdit::SuggestConversationTitle {
                id: target,
                card: primary.unwrap(),
                expected_revision: model.views[0].revision,
                title: "New chat title".into(),
                source: crate::model::ChannelTitleSource::Provider,
            },
            5 => ModelEdit::CreateChannel {
                id: ChannelId::new(),
                repository: agent.spec.target.repository.clone(),
                title: "Independent channel".into(),
                title_source: Default::default(),
                checkout: None,
            },
            6 => ModelEdit::OpenProject {
                repository: "/other/.git".into(),
                name: "Other".into(),
                kind: ProjectKind::Git,
            },
            7 => ModelEdit::ReopenProject {
                repository: "/other/.git".into(),
                name: "Other".into(),
                kind: ProjectKind::Git,
            },
            _ => unreachable!(),
        });
        if let Some(edit) = &edge {
            // The observer receives canonical metadata on its own connection,
            // before the publisher receives its pending Insert receipt.
            let sequence = model.sequence + 1;
            let effects = match edit {
                ModelEdit::AgentsChanged => EditEffects {
                    agents: vec![agent.clone()],
                    ..Default::default()
                },
                ModelEdit::RetitleChannel { .. }
                | ModelEdit::SuggestChannelTitle { .. }
                | ModelEdit::SuggestConversationTitle { .. } => {
                    let mut host = model.clone();
                    retitle(&mut host, edit);
                    EditEffects {
                        channels: vec![host.channel(target).unwrap().clone()],
                        ..Default::default()
                    }
                }
                ModelEdit::CreateChannel {
                    id,
                    repository,
                    title,
                    ..
                } => channel_effect(shared(*id, repository, title, 100)),
                ModelEdit::OpenProject {
                    repository,
                    name,
                    kind,
                }
                | ModelEdit::ReopenProject {
                    repository,
                    name,
                    kind,
                } => EditEffects {
                    projects: vec![ModelProject {
                        repository: repository.clone(),
                        name: name.clone(),
                        kind: *kind,
                        ordinal: 1,
                    }],
                    ..Default::default()
                },
                _ => unreachable!(),
            };
            let update = observed(&app.workspace_model, sequence, edit.clone(), effects);
            drop(app.apply_workspace_model_update(update));
        }
        let newer_metadata = (
            app.workspace_model.channels.clone(),
            app.workspace_model.projects.clone(),
        );
        let receipt = view_receipt(
            ModelEdit::ChangeView {
                scope: scope.clone(),
                operation: *operation,
                expected_revision: *revision,
                change,
            }
            .into(),
            &model,
            Some(*revision),
        );
        drop(app.apply_workspace_model_update(receipt.clone()));
        if let Some(primary) = primary {
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                vec![primary, card]
            );
            assert_eq!(app.workspace.focused(), Some(primary));
            assert_eq!(app.workspace_model.channels, newer_metadata.0);
            assert_eq!(app.workspace_model.projects, newer_metadata.1);
            let expected_title = match metadata_edge {
                2 => Some("New manual title"),
                3 => Some("New provider title"),
                4 => Some("New chat title"),
                _ => None,
            };
            if let Some(title) = expected_title {
                assert_eq!(app.workspace_model.channel(target).unwrap().title, title);
                assert_eq!(
                    app.durable
                        .channels
                        .iter()
                        .find(|channel| channel.id == target)
                        .unwrap()
                        .title,
                    title
                );
            }
            let current = app.workspace_model.clone();
            drop(app.apply_workspace_model_update(connected(current)));
            assert_eq!(
                app.workspace.order().collect::<Vec<_>>(),
                vec![primary, card]
            );
            assert_eq!(app.workspace.focused(), Some(primary));
        }
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.chat_start_pending(card));
        assert!(
            app.workspace_model
                .views
                .iter()
                .find(|view| view.scope == scope)
                .unwrap()
                .panes
                .iter()
                .any(|pane| pane.id == card)
        );
        if let Some(primary) = primary {
            // A genuinely newer complete view remains authoritative even
            // when the original Insert receipt is delivered again.
            let mut removed = app.workspace_model.clone();
            removed.sequence += 1;
            // The agent's close commits both its removal and the pane
            // tombstone, which the observer reads on reconnect.
            removed.agents.retain(|entry| entry.id != agent.id);
            let view = removed
                .views
                .iter_mut()
                .find(|view| view.scope == scope)
                .unwrap();
            view.apply(&Change::Remove { id: card }).unwrap();
            view.revision += 1;
            drop(
                app.apply_workspace_model_update(connected_with_closed(
                    removed.clone(),
                    vec![card],
                )),
            );
            assert!(!app.card_state(card).unwrap().existence.is_open());
            drop(app.apply_workspace_model_update(receipt));
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![primary]);
            assert!(!app.card_state(card).unwrap().existence.is_open());
            assert_eq!(app.workspace_model.views, removed.views);
        }
    }
}

#[test]
fn late_view_snapshot_preserves_observed_channel_and_project_removal() {
    use crate::workspace_model::views::{Scope, View};
    for close_project in [false, true] {
        let (mut app, _, repository) = app_with_project();
        let channel = ChannelId::new();
        let mut original = registry(vec![shared(channel, &repository, "Original", 0)]);
        original.views.push(View::empty(Scope::Channel(channel)));
        assert!(app.install_workspace_model_snapshot(original.clone()));
        let edit = if close_project {
            ModelEdit::CloseProject {
                repository: repository.clone(),
            }
        } else {
            ModelEdit::DeleteChannel { id: channel }
        };
        let next_sequence = original.sequence + 2;
        let removed_projects = close_project
            .then(|| repository.clone())
            .into_iter()
            .collect();
        let update = observed(
            &original,
            next_sequence,
            edit,
            EditEffects {
                views: vec![crate::workspace_model::delta::ViewRevision {
                    scope: Scope::Channel(channel),
                    before: Some(original.views[0].revision),
                    after: None,
                }],
                removed_channels: vec![channel],
                removed_projects,
                ..Default::default()
            },
        );
        drop(app.apply_workspace_model_update(update));
        let metadata = app.workspace_model.clone();
        original.sequence += 1;
        original.views[0].revision += 1;
        assert!(app.install_workspace_model_snapshot(original.clone()));
        assert_eq!(app.workspace_model.sequence, next_sequence);
        assert_eq!(app.workspace_model.channels, metadata.channels);
        assert_eq!(app.workspace_model.projects, metadata.projects);
        assert_eq!(
            app.workspace_model.closed_projects,
            metadata.closed_projects
        );
        assert!(
            app.workspace_model.views.is_empty(),
            "the older snapshot cannot restore the deleted scope"
        );
    }
}

#[test]
fn edge_views_install_by_revision_and_fence_older_snapshots() {
    use crate::workspace_model::{
        delta::ViewChanges,
        views::{Scope, View},
    };
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let mut original = registry(vec![shared(channel, &repository, "Original", 0)]);
    original.sequence = 4;
    original.views.push(View {
        revision: 3,
        ..View::empty(scope.clone())
    });
    assert!(app.install_workspace_model_snapshot(original.clone()));
    let at = |revision| View {
        revision,
        ..View::empty(scope.clone())
    };
    let mut retitled = original.channels[0].clone();
    retitled.title = String::new();
    let changes = |views, channels| EdgeChanges {
        identity: None,
        views: ViewChanges {
            sequence: 0,
            observed: HashMap::new(),
            views,
            removed: vec![],
            absent: vec![],
        },
        effects: EditEffects {
            channels,
            ..Default::default()
        },
    };
    let change = || ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 0,
        operation: uuid::Uuid::new_v4(),
        change: crate::workspace_model::views::Change::Remove {
            id: crate::model::CardId::new(),
        },
    };
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: 6,
        edit: change(),
        changes: changes(vec![at(7)], vec![retitled.clone()]),
    }));
    assert_eq!(app.workspace_model.views, vec![at(7)]);
    assert_eq!(app.workspace_model.channels, vec![retitled]);
    assert_eq!(app.shared_views.snapshot_sequence, 4);
    // A reconnect snapshot recovers unrelated rows while preserving newer edge rows.
    let mut older = original.clone();
    older.sequence = 5;
    assert!(app.install_workspace_model_snapshot(older));
    assert_eq!(app.workspace_model.views, vec![at(7)]);

    // A stale edge still brings a view a read took past the snapshot,
    // but neither rewinds one nor revives a scope the snapshot lacks.
    let other = Scope::Channel(ChannelId::new());
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: 5,
        edit: change(),
        changes: changes(
            vec![at(9), View::empty(other.clone())],
            vec![original.channels[0].clone()],
        ),
    }));
    assert_eq!(app.workspace_model.views, vec![at(9)]);
    assert_eq!(app.workspace_model.channels[0].title, "");
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: 5,
        edit: change(),
        changes: changes(vec![at(8)], vec![]),
    }));
    assert_eq!(app.workspace_model.views, vec![at(9)]);
}

#[test]
fn bulk_view_removals_preserve_newer_incarnations_and_fence_missing_scopes() {
    use crate::workspace_model::views::{Scope, View};

    let (mut app, _, repository) = app_with_project();
    let view = |name: &str, revision| View {
        revision,
        ..View::empty(Scope::Worktree {
            repository: repository.clone(),
            path: repository.join(name),
        })
    };
    let first = view("first", 2);
    let retired = view("retired", 4);
    let recreated = view("recreated", 9);
    let last = view("last", 6);
    let missing = view("missing", 1);
    app.workspace_model.views = vec![
        first.clone(),
        retired.clone(),
        recreated.clone(),
        last.clone(),
    ];
    app.shared_views
        .view_sequences
        .insert(recreated.scope.clone(), 30);

    let removal = ViewChanges {
        sequence: 20,
        removed: vec![
            (retired.scope.clone(), 4),
            (recreated.scope.clone(), 8),
            (missing.scope.clone(), 1),
            (retired.scope.clone(), 3),
        ],
        ..Default::default()
    };
    assert!(app.install_edge_views(removal.clone(), true));
    assert!(!app.install_edge_views(removal, true));
    assert_eq!(app.workspace_model.views, [first, recreated.clone(), last]);
    assert_eq!(app.shared_views.view_sequences[&recreated.scope], 30);
    assert!(
        !app.shared_views
            .scope_absences
            .contains_key(&recreated.scope)
    );
    for scope in [&retired.scope, &missing.scope] {
        assert_eq!(app.shared_views.view_sequences[scope], 20);
        assert_eq!(app.shared_views.scope_absences[scope], 20);
    }

    assert!(!app.install_edge_views(
        ViewChanges {
            sequence: 20,
            views: vec![retired, missing],
            ..Default::default()
        },
        true,
    ));
    assert!(app.install_edge_views(
        ViewChanges {
            sequence: 21,
            views: vec![view("retired", 10)],
            ..Default::default()
        },
        true,
    ));
    assert_eq!(app.workspace_model.views.last(), Some(&view("retired", 10)));
}

#[test]
fn scoped_absence_removes_newer_window_data_and_preserves_later_recreation() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let at = |revision| View {
        revision,
        ..View::empty(scope.clone())
    };
    let mut initial = registry(vec![shared(channel, &repository, "Work", 0)]);
    initial.sequence = 4;
    initial.views = vec![at(10)];
    assert!(app.install_workspace_model_snapshot(initial));
    assert!(app.install_edge_views(
        ViewChanges {
            sequence: 13,
            views: vec![at(13)],
            ..Default::default()
        },
        true
    ));
    let mut older_mirror = Mirror::new(&[at(10)]);
    let absent = older_mirror.install_at(scope.clone(), None, 20);
    assert!(app.install_edge_views(absent, true));
    assert!(
        app.workspace_model.views.is_empty(),
        "query absence is authoritative beyond the mirror's old revision"
    );
    assert!(!app.install_edge_views(
        ViewChanges {
            sequence: 15,
            views: vec![at(15)],
            ..Default::default()
        },
        true
    ));
    assert!(
        app.workspace_model.views.is_empty(),
        "an older presence cannot undo a later absence"
    );
    assert!(app.install_edge_views(
        ViewChanges {
            sequence: 21,
            views: vec![at(30)],
            ..Default::default()
        },
        true
    ));
    assert!(!app.install_edge_views(older_mirror.install_at(scope.clone(), None, 20), true));
    assert_eq!(
        app.workspace_model.views,
        vec![at(30)],
        "a delayed absence cannot erase a recreated scope"
    );
}

/// A run queued for an agent leaves the agent's record as it was, so only the
/// edge says that something waits for its conversation now.
#[test]
fn a_queued_run_is_read_though_its_agent_did_not_change() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let card = super::super::chat_ui::tests::live_chat(&mut app, None);
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("the card holds a chat");
    };
    let mut agent = super::super::channel_ui::close_tests::agent(&runtime.session);
    agent.origin = crate::agent_execution::Origin::User;
    app.workspace_model.agents.push(agent.clone());
    let mut other = agent.clone();
    other.id = crate::model::AgentId::new();
    other.session = None;
    app.workspace_model.agents.push(other.clone());
    let mut sequence = 0;
    let mut edge = |agent| {
        sequence += 1;
        let changes = EdgeChanges {
            effects: EditEffects {
                agents: vec![agent],
                ..Default::default()
            },
            ..Default::default()
        };
        app.install_edge(sequence, &ModelEdit::AgentsChanged, changes, true)
            .unwrap()
    };
    let queued = edge(agent);
    assert!(!queued.changed);
    assert!(queued.task.units() > 0, "the chat reads what waits");
    assert_eq!(edge(other).task.units(), 0, "no pane here shows it");
}

#[test]
fn delayed_reconnect_baseline_never_resurrects_a_deleted_scope() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let mut baseline = registry(vec![shared(channel, &repository, "Work", 0)]);
    baseline.sequence = 100;
    baseline.views = vec![View {
        revision: 80,
        ..View::empty(scope.clone())
    }];
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    drop(app.apply_changed_edge(
        120,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: ViewChanges {
                sequence: 120,
                removed: vec![(scope.clone(), 80)],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert!(app.workspace_model.views.is_empty());
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    assert!(
        app.workspace_model.views.is_empty(),
        "a delayed reconnect baseline cannot resurrect a deleted scope"
    );
    let recreated = View {
        revision: 130,
        ..View::empty(scope)
    };
    drop(app.apply_changed_edge(
        130,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: ViewChanges {
                sequence: 130,
                views: vec![recreated.clone()],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    baseline.views.clear();
    baseline.sequence = 110;
    assert!(app.install_workspace_model_snapshot(baseline));
    assert_eq!(
        app.workspace_model.views,
        vec![recreated],
        "a baseline's older absence cannot delete a later scope incarnation"
    );
}

#[test]
fn delayed_conflict_read_cannot_restore_a_scope_omitted_by_a_complete_snapshot() {
    use crate::workspace_model::views::{Change, Scope, View};

    let (mut app, _, repository) = app_with_project();
    let scope = Scope::Worktree {
        path: repository.join("checkout"),
        repository,
    };
    let original = View {
        revision: 8,
        ..View::empty(scope.clone())
    };
    let mut snapshot = registry(vec![]);
    snapshot.sequence = 10;
    snapshot.views.push(original.clone());
    let identity = snapshot.identity;
    let mut mirror = Mirror::for_model(&snapshot);
    assert!(app.install_workspace_model_snapshot(snapshot.clone()));
    snapshot.sequence = 20;
    snapshot.views.clear();
    assert!(app.install_workspace_model_snapshot(snapshot));

    let views = mirror.install_at(scope.clone(), Some(original), 12);
    drop(
        app.apply_workspace_model_update(ModelUpdate::ScopeConflicted {
            identity: Some(identity),
            scope: scope.clone(),
            operation: uuid::Uuid::new_v4(),
            change: Change::Remove { id: CardId::new() },
            views,
            error: "view changed".into(),
        }),
    );
    assert!(app.workspace_model.views.is_empty());

    // A late receipt can carry a separate view read taken after the snapshot.
    let recreated = View {
        revision: 21,
        ..View::empty(scope.clone())
    };
    let mut views = mirror.install_at(scope, Some(recreated.clone()), 22);
    views.sequence = 12;
    drop(app.apply_changed_edge(
        12,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            identity: Some(identity),
            views,
            ..Default::default()
        },
    ));
    assert_eq!(app.workspace_model.views, vec![recreated]);
}

#[test]
fn complete_snapshots_release_scope_history_without_forgetting_newer_observations() {
    use crate::workspace_model::views::{Scope, View};

    let (mut app, _, repository) = app_with_project();
    let mut snapshot = registry(vec![]);
    snapshot.sequence = 10;
    assert!(app.install_workspace_model_snapshot(snapshot.clone()));
    let worktree = |name: String| Scope::Worktree {
        path: repository.join(name),
        repository: repository.clone(),
    };
    let retired: Vec<_> = (0..128)
        .map(|index| worktree(format!("retired-{index}")))
        .collect();
    let newer = worktree("recent".into());
    let removal = ViewChanges {
        sequence: 20,
        removed: retired.iter().cloned().map(|scope| (scope, 17)).collect(),
        ..Default::default()
    };
    assert!(!app.install_edge_views(removal.clone(), true));
    assert_eq!(app.shared_views.view_sequences.len(), retired.len());
    assert_eq!(app.shared_views.scope_absences.len(), retired.len());
    assert!(!app.install_edge_views(
        ViewChanges {
            absent: vec![(newer.clone(), 40)],
            ..Default::default()
        },
        true,
    ));

    snapshot.sequence = 30;
    snapshot.views.push(View {
        revision: 25,
        ..View::empty(newer.clone())
    });
    assert!(app.install_workspace_model_snapshot(snapshot));
    assert!(app.workspace_model.views.is_empty());
    assert_eq!(
        app.shared_views.view_sequences,
        HashMap::from([(newer.clone(), 40)])
    );
    assert_eq!(
        app.shared_views.scope_absences,
        HashMap::from([(newer, 40)])
    );

    assert!(!app.install_edge_views(removal, false));
    assert!(!app.install_edge_views(
        ViewChanges {
            absent: retired.into_iter().map(|scope| (scope, 30)).collect(),
            ..Default::default()
        },
        false,
    ));
    assert_eq!(app.shared_views.view_sequences.len(), 1);
    assert_eq!(app.shared_views.scope_absences.len(), 1);
}

#[test]
fn compacted_worktree_view_stays_initialized_through_recreation() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Pane, Scope, View},
    };
    let (mut app, project, repository) = app_with_project();
    let path = PathBuf::from("/repo/removed-worktree");
    let scope = Scope::Worktree {
        repository: repository.clone(),
        path: path.clone(),
    };
    // The view removal can arrive before the window refreshes the worktree list.
    app.sidebar_model.projects[0]
        .worktrees
        .push(crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            path.clone(),
            None,
        ));
    app.known_worktree_roots.insert(path);
    let channel = ChannelId::new();
    let card = app.workspace.focused().unwrap();
    let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    let mut local_channel = local(channel, project, "Current work", 0);
    local_channel.shared = true;
    local_channel.cards = vec![card];
    local_channel.focused = Some(card);
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(local_channel);
    durable.active_channel = Some(channel);

    let current_view = View {
        revision: 3,
        panes: vec![pane.clone()],
        ..View::empty(channel)
    };
    let mut initial = registry(vec![shared(channel, &repository, "Current work", 0)]);
    initial.sequence = 4;
    initial.views = vec![
        current_view.clone(),
        View {
            revision: 4,
            ..View::empty(scope.clone())
        },
    ];
    let identity = initial.identity;
    let mut mirror = Mirror::for_model(&initial);
    assert!(app.install_workspace_model_snapshot(initial));
    app.shared_views
        .initialize(current_view.scope.clone(), vec![pane]);
    app.shared_views.initialize(scope.clone(), vec![]);
    let published = intercept_publishes(&mut app);
    let assert_pane_unchanged = |app: &Cagents| {
        assert!(app.card_state(card).unwrap().existence.is_open());
        assert!(app.shared_views.closed.is_empty());
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.durable.channels[0].cards, vec![card]);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![card]);
        assert_eq!(app.workspace.focused(), Some(card));
        assert!(app.shared_views.scope_settled(&scope));
        for edit in drain(&published) {
            assert!(
                !matches!(
                    edit,
                    ModelEdit::SeedView { .. } | ModelEdit::ChangeView { .. }
                ),
                "unexpected view publication: {edit:?}"
            );
        }
    };

    let edit = ModelEdit::AgentsChanged;
    let effects = EditEffects {
        views: vec![ViewRevision {
            scope: scope.clone(),
            before: Some(4),
            after: None,
        }],
        ..Default::default()
    };
    let mut removal = mirror.apply(&edit, &effects).changes;
    removal.sequence = 5;
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: 5,
        edit,
        changes: EdgeChanges {
            identity: Some(identity),
            views: removal,
            effects,
        },
    }));
    assert_eq!(app.workspace_model.views, vec![current_view.clone()]);
    assert_eq!(app.shared_views.scope_absences.get(&scope), Some(&5));
    assert_pane_unchanged(&app);

    let edit = ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![],
        closed: vec![],
    };
    let recreated = View {
        revision: 6,
        ..View::empty(scope.clone())
    };
    let effects = EditEffects {
        views: vec![ViewRevision {
            scope: scope.clone(),
            before: None,
            after: Some(recreated.revision),
        }],
        ..Default::default()
    };
    assert_eq!(
        mirror.apply(&edit, &effects).unresolved,
        vec![scope.clone()]
    );
    let views = mirror.install_at(scope.clone(), Some(recreated.clone()), 6);
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: 6,
        edit,
        changes: EdgeChanges {
            identity: Some(identity),
            views,
            effects,
        },
    }));
    assert_eq!(app.workspace_model.views, vec![current_view, recreated]);
    assert_pane_unchanged(&app);
}

#[test]
fn scoped_reads_ahead_of_the_edge_fence_later_but_older_full_snapshots() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let at = |revision| View {
        revision,
        ..View::empty(scope.clone())
    };
    let mut baseline = registry(vec![shared(channel, &repository, "Work", 0)]);
    baseline.sequence = 4;
    baseline.views = vec![at(4)];
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    let mut mirror = Mirror::new(&baseline.views);
    let ahead = mirror.install_at(scope.clone(), Some(at(10)), 10);
    drop(app.apply_changed_edge(
        5,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: ahead,
            ..Default::default()
        },
    ));
    assert_eq!(app.workspace_model.sequence, 5);
    baseline.sequence = 8;
    baseline.views = vec![at(8)];
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    assert_eq!(
        app.workspace_model.views,
        vec![at(10)],
        "the scope read is newer even though the full snapshot overtook the edge sequence"
    );
    let absent = mirror.install_at(scope.clone(), None, 20);
    drop(app.apply_changed_edge(
        9,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: absent,
            ..Default::default()
        },
    ));
    baseline.sequence = 18;
    baseline.views = vec![at(18)];
    assert!(app.install_workspace_model_snapshot(baseline));
    assert!(
        app.workspace_model.views.is_empty(),
        "a later full snapshot can still predate an already observed absence"
    );
}

#[test]
fn newer_scoped_presence_preserves_ancestors_across_an_older_reconnect_absence() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let mut baseline = registry(vec![shared(channel, &repository, "Work", 0)]);
    baseline.sequence = 4;
    baseline.projects = vec![ModelProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    }];
    baseline.views = vec![View {
        revision: 4,
        ..View::empty(scope.clone())
    }];
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    let mut mirror = Mirror::new(&baseline.views);
    drop(app.apply_changed_edge(
        5,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: mirror.install_at(
                scope.clone(),
                Some(View {
                    revision: 10,
                    ..View::empty(scope.clone())
                }),
                10,
            ),
            ..Default::default()
        },
    ));
    baseline.sequence = 8;
    baseline.projects.clear();
    baseline.channels.clear();
    baseline.views.clear();
    baseline.closed_projects.push(repository.clone());
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    assert!(app.workspace_model.project(&repository).is_some());
    assert!(app.workspace_model.channel(channel).is_some());
    assert_eq!(app.workspace_model.views.len(), 1);
    assert!(
        !app.workspace_model.closed_projects.contains(&repository),
        "positive scope evidence newer than the reconnect baseline also fences its old ancestor close"
    );
    drop(app.apply_changed_edge(
        9,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: mirror.install_at(scope, None, 20),
            ..Default::default()
        },
    ));
    baseline.sequence = 18;
    assert!(app.install_workspace_model_snapshot(baseline));
    assert!(app.workspace_model.project(&repository).is_none());
    assert!(app.workspace_model.channel(channel).is_none());
    assert!(
        app.workspace_model.views.is_empty(),
        "a newer absence alone never protects old parent metadata"
    );
}

#[test]
fn review2789_ahead_scope_must_not_discard_reconnect_metadata() {
    use crate::model::{BrowserId, BrowserRestoreFidelity, BrowserSession};
    use crate::workspace_model::views::{Pane, Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let pane = Pane {
        id: CardId::new(),
        title: "Browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: None,
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: BrowserRestoreFidelity::UrlOnly,
        }),
    };
    let mut baseline = registry(vec![shared(channel, &repository, "Old channel", 0)]);
    baseline.sequence = 4;
    baseline.projects = vec![ModelProject {
        repository: repository.clone(),
        name: "Old project".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    }];
    baseline.views = vec![View {
        revision: 4,
        panes: vec![pane.clone()],
        ..View::empty(scope.clone())
    }];
    assert!(app.install_workspace_model_snapshot(baseline.clone()));

    // A publisher's older receipt resolves its scope at sequence 10.
    // The observer's reconnect baseline was captured at 8, but arrives later.
    let mut mirror = Mirror::for_model(&baseline);
    let mut resized = pane;
    resized.width_fraction = 0.7;
    let ahead = mirror.install_at(
        scope.clone(),
        Some(View {
            revision: 9,
            panes: vec![resized],
            ..View::empty(scope.clone())
        }),
        10,
    );
    drop(app.install_changed_edge(
        5,
        &ModelEdit::SeedView {
            scope: scope.clone(),
            panes: vec![],
            closed: vec![],
        },
        EdgeChanges {
            views: ahead,
            ..Default::default()
        },
    ));
    // Peer metadata edits at 6 and 7 are recovered by this baseline.
    baseline.sequence = 8;
    baseline.projects[0].name = "New project".into();
    baseline.projects[0].ordinal = 2;
    baseline.channels[0].title = "New channel".into();
    baseline.channels[0].ordinal = 3;
    baseline.views[0].revision = 8;
    baseline.views[0].panes[0].width_fraction = 0.6;
    assert!(app.install_workspace_model_snapshot(baseline));
    assert_eq!(app.workspace_model.views[0].revision, 9);
    assert_eq!(app.workspace_model.views[0].panes[0].width_fraction, 0.7);
    assert_eq!(app.shared_views.snapshot_sequence, 8);
    assert_eq!(
        (
            app.workspace_model.channels[0].title.as_str(),
            app.workspace_model.projects[0].name.as_str(),
        ),
        ("New channel", "New project"),
        "a newer view proves ancestor presence, not the freshness of cached ancestor fields"
    );
    assert_eq!(app.workspace_model.projects[0].ordinal, 2);
    assert_eq!(app.workspace_model.channels[0].ordinal, 3);
}

#[test]
fn reconnect_project_metadata_uses_its_own_clock_despite_a_newer_child() {
    for project_sequence in [None, Some(7), Some(8), Some(9)] {
        for baseline_has_project in [false, true] {
            let (mut app, _, repository) = app_with_project();
            let channel = ChannelId::new();
            let mut baseline = registry(vec![shared(channel, &repository, "Old channel", 0)]);
            baseline.sequence = 4;
            baseline.projects.push(ModelProject {
                repository: repository.clone(),
                name: "Old project".into(),
                kind: ProjectKind::Git,
                ordinal: 0,
            });
            assert!(app.install_workspace_model_snapshot(baseline.clone()));
            if let Some(sequence) = project_sequence {
                let mut project = baseline.projects[0].clone();
                project.name = "Observed project".into();
                project.ordinal = 2;
                drop(app.install_changed_edge(
                    sequence,
                    &ModelEdit::OpenProject {
                        repository: repository.clone(),
                        name: project.name.clone(),
                        kind: project.kind,
                    },
                    EdgeChanges {
                        effects: EditEffects {
                            projects: vec![project],
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                ));
            }
            let child = shared(channel, &repository, "New child title", 3);
            drop(app.install_changed_edge(
                10,
                &ModelEdit::RetitleChannel {
                    id: channel,
                    title: child.title.clone(),
                },
                EdgeChanges {
                    effects: EditEffects {
                        channels: vec![child.clone()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ));
            let cached = app.workspace_model.projects[0].clone();
            baseline.sequence = 8;
            baseline.projects[0].name = "Recovered project".into();
            baseline.projects[0].ordinal = 1;
            let recovered = baseline.projects[0].clone();
            if !baseline_has_project {
                baseline.projects.clear();
                baseline.closed_projects.push(repository.clone());
            }
            assert!(app.install_workspace_model_snapshot(baseline));
            let expected =
                if !baseline_has_project || project_sequence.is_some_and(|sequence| sequence > 8) {
                    cached
                } else {
                    recovered
                };
            assert_eq!(app.workspace_model.projects, vec![expected]);
            assert_eq!(app.workspace_model.channels, vec![child]);
            assert!(app.workspace_model.closed_projects.is_empty());
            assert_eq!(app.shared_views.snapshot_sequence, 8);
        }
    }
}

#[test]
fn newer_receipt_does_not_discard_an_unrelated_earlier_observer_edge() {
    let (mut app, _, repository) = app_with_project();
    let first = ChannelId::new();
    let second = ChannelId::new();
    let mut baseline = registry(vec![
        shared(first, &repository, "First", 0),
        shared(second, &repository, "Second", 1),
    ]);
    baseline.sequence = 100;
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    let mut newer = baseline.channels[0].clone();
    newer.title = "First at 120".into();
    drop(app.apply_workspace_model_update(ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: baseline.identity,
            sequence: 120,
            effects: EditEffects {
                channels: vec![newer.clone()],
                ..Default::default()
            },
        },
        edit: ModelEdit::RetitleChannel {
            id: first,
            title: newer.title.clone(),
        },
        views: ViewChanges::default(),
    }));
    let mut earlier = baseline.channels[1].clone();
    earlier.title = "Second at 110".into();
    drop(app.apply_changed_edge(
        110,
        &ModelEdit::RetitleChannel {
            id: second,
            title: earlier.title.clone(),
        },
        EdgeChanges {
            effects: EditEffects {
                channels: vec![earlier.clone()],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert_eq!(app.workspace_model.channel(first), Some(&newer));
    assert_eq!(app.workspace_model.channel(second), Some(&earlier));
    assert_eq!(
        app.shared_views.snapshot_sequence, 100,
        "a partial receipt is never a full snapshot watermark"
    );
    assert!(app.install_workspace_model_snapshot(baseline));
    assert_eq!(app.workspace_model.channel(first), Some(&newer));
    assert_eq!(app.workspace_model.channel(second), Some(&earlier));
}

#[test]
fn closed_identity_survives_deleted_scope_reconnect_until_registry_changes() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let card = CardId::new();
    let scope = Scope::Channel(channel);
    let mut baseline = registry(vec![shared(channel, &repository, "Work", 0)]);
    baseline.sequence = 4;
    baseline.views = vec![View {
        revision: 3,
        ..View::empty(scope.clone())
    }];
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: baseline.clone(),
            closed: vec![],
        }),
    );
    drop(app.apply_changed_edge(
        5,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: ViewChanges {
                sequence: 5,
                removed: vec![(scope, 3)],
                ..Default::default()
            },
            effects: EditEffects {
                closed: vec![card],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    baseline.sequence = 6;
    baseline.views.clear();
    // Cascading the scope deletes its retired rows; the live window keeps
    // the already observed close across a connection loss.
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: baseline.clone(),
            closed: vec![],
        }),
    );
    assert!(app.shared_views.closed.contains(&card));
    assert!(app.shared_chat_creation_revoked(card, None));
    baseline.identity = uuid::Uuid::new_v4();
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: baseline,
            closed: vec![],
        }),
    );
    assert!(
        !app.shared_views.closed.contains(&card),
        "closed identities belong to one registry"
    );
}

#[test]
fn absent_close_survives_scope_deletion_and_blocks_a_delayed_agent_arrival() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Change, Scope, View},
    };
    for seed_closed in [false, true] {
        let (mut app, mut agent, pane, destination) = managed_display_fixture();
        let source = agent.placement.clone();
        let Scope::Channel(source_channel) = source.clone() else {
            unreachable!()
        };
        agent.placement = Scope::Channel(destination);
        agent.spec.target.placement = Some(agent.placement.clone());
        let identity = app.workspace_model.identity;
        let mut baseline = app.workspace_model.clone();
        baseline.sequence = 10;
        baseline.agents.clear();
        for view in &mut baseline.views {
            view.revision = 10;
            view.panes.clear();
            view.retired.clear();
        }
        let (sent, requests) = test_model_channel();
        app.workspace_model_tx = sent;
        drop(
            app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
                proof: None,
                model: baseline,
                closed: vec![],
            }),
        );
        assert!(!app.durable.cards.iter().any(|card| card.id == pane.id));
        let edit = if seed_closed {
            ModelEdit::SeedView {
                scope: source.clone(),
                panes: vec![],
                closed: vec![pane.id],
            }
        } else {
            ModelEdit::ChangeView {
                scope: source.clone(),
                expected_revision: 10,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane.id },
            }
        };
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 11,
            edit,
            changes: EdgeChanges {
                identity: Some(identity),
                views: ViewChanges {
                    sequence: 11,
                    views: vec![View {
                        scope: source.clone(),
                        revision: 11,
                        panes: vec![],
                        retired: vec![pane.id],
                        chat_pane_successions: Vec::new(),
                    }],
                    ..Default::default()
                },
                effects: EditEffects {
                    views: vec![ViewRevision {
                        scope: source.clone(),
                        before: Some(10),
                        after: Some(11),
                    }],
                    closed: vec![pane.id],
                    ..Default::default()
                },
            },
        }));
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 12,
            edit: ModelEdit::DeleteChannel { id: source_channel },
            changes: EdgeChanges {
                identity: Some(identity),
                views: ViewChanges {
                    sequence: 12,
                    removed: vec![(source.clone(), 11)],
                    ..Default::default()
                },
                effects: EditEffects {
                    views: vec![ViewRevision {
                        scope: source.clone(),
                        before: Some(11),
                        after: None,
                    }],
                    removed_channels: vec![source_channel],
                    ..Default::default()
                },
            },
        }));
        assert!(
            !app.workspace_model
                .views
                .iter()
                .any(|view| view.retired.contains(&pane.id)),
            "scope deletion erased the only view tombstone"
        );
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: 13,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges {
                identity: Some(identity),
                effects: EditEffects {
                    agents: vec![agent.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
        }));
        assert!(
            crate::workspace_model::views::managed_display(&app.workspace_model, &agent).is_some(),
            "without the retained closed-identity fence, this otherwise valid delayed agent would be adopted"
        );
        assert_eq!(app.workspace_model.agents, vec![agent]);
        assert!(
            app.shared_views.closed.contains(&pane.id),
            "the close is retained without a reconnect after its scope disappears"
        );
        assert!(
            !app.durable.cards.iter().any(|card| card.id == pane.id),
            "a delayed agent row must not adopt the explicitly closed pane in another channel"
        );
        assert!(
            !app.cards.contains_key(&pane.id),
            "no runtime or attachment may be admitted for that pane"
        );
        assert!(
            !std::iter::from_fn(|| requests.try_recv().ok()).any(|edit| match edit {
                ModelEdit::SeedView { panes, .. } =>
                    panes.iter().any(|candidate| candidate.id == pane.id),
                ModelEdit::ChangeView {
                    change:
                        Change::Insert {
                            pane: candidate, ..
                        }
                        | Change::InsertIfEmpty { pane: candidate },
                    ..
                } => candidate.id == pane.id,
                _ => false,
            }),
            "the delayed agent must not publish a replacement membership"
        );
    }
}

#[test]
fn baseline_closed_identities_fence_adoption_before_reconciliation() {
    use crate::workspace_model::views::Scope;
    let (mut app, agent, pane, destination) = managed_display_fixture();
    let mut replacement = app.workspace_model.clone();
    replacement.identity = uuid::Uuid::new_v4();
    replacement.sequence = 100;
    assert!(!app.durable.cards.iter().any(|card| card.id == pane.id));
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: replacement,
            closed: vec![pane.id],
        }),
    );
    assert!(app.shared_views.closed.contains(&pane.id));
    assert!(
        !app.durable.cards.iter().any(|card| card.id == pane.id),
        "closed identity must fence both managed and ordinary projection before adoption"
    );
    assert!(!app.cards.contains_key(&pane.id));
    assert!(app.shared_chat_creation_revoked(pane.id, Some(&Scope::Channel(destination))));
    assert!(app.adopt_execution_agent(&agent).is_none());
}

#[test]
fn newer_live_children_fence_old_ancestor_closes_but_absence_does_not() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let scope = Scope::Channel(channel);
    let mut baseline = registry(vec![shared(channel, &repository, "Work", 0)]);
    baseline.sequence = 100;
    baseline.projects.push(ModelProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    });
    baseline.views.push(View {
        revision: 100,
        ..View::empty(scope.clone())
    });
    assert!(app.install_workspace_model_snapshot(baseline));
    drop(app.apply_changed_edge(
        120,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            views: ViewChanges {
                sequence: 120,
                views: vec![View {
                    revision: 120,
                    ..View::empty(scope.clone())
                }],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    drop(app.apply_changed_edge(
        110,
        &ModelEdit::CloseProject {
            repository: repository.clone(),
        },
        EdgeChanges {
            effects: EditEffects {
                removed_projects: vec![repository.clone()],
                removed_channels: vec![channel],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert!(
        app.workspace_model.project(&repository).is_some(),
        "a newer live scope proves an older close was followed by reopening"
    );
    assert!(app.workspace_model.channel(channel).is_some());
    // A later empty-scope read, unlike live scope evidence, does not imply
    // reopening and cannot keep a correctly closed project alive.
    app.install_edge_views(
        ViewChanges {
            absent: vec![(scope, 130)],
            ..Default::default()
        },
        true,
    );
    drop(app.apply_changed_edge(
        125,
        &ModelEdit::CloseProject {
            repository: repository.clone(),
        },
        EdgeChanges {
            effects: EditEffects {
                removed_projects: vec![repository.clone()],
                removed_channels: vec![channel],
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert!(app.workspace_model.project(&repository).is_none());
    assert!(app.workspace_model.channel(channel).is_none());
}

#[test]
fn project_close_fences_delayed_navigation_even_after_reopen() {
    use crate::workspace_model::{NavigationItem, NavigationOrder};
    for close_before_reopen in [false, true] {
        let (mut app, _, repository) = app_with_project();
        let project = ModelProject {
            repository: repository.clone(),
            name: "repo".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        };
        let mut baseline = registry(Vec::new());
        baseline.sequence = 10;
        baseline.projects.push(project.clone());
        assert!(app.install_workspace_model_snapshot(baseline));
        let reopened = EdgeChanges {
            effects: EditEffects {
                projects: vec![project],
                ..Default::default()
            },
            ..Default::default()
        };
        let closed = EdgeChanges {
            effects: EditEffects {
                removed_projects: vec![repository.clone()],
                ..Default::default()
            },
            ..Default::default()
        };
        let reopen_edit = ModelEdit::ReopenProject {
            repository: repository.clone(),
            name: "repo".into(),
            kind: ProjectKind::Git,
        };
        let close_edit = ModelEdit::CloseProject {
            repository: repository.clone(),
        };
        if close_before_reopen {
            drop(app.apply_changed_edge(12, &close_edit, closed));
            drop(app.apply_changed_edge(13, &reopen_edit, reopened));
        } else {
            drop(app.apply_changed_edge(13, &reopen_edit, reopened));
            drop(app.apply_changed_edge(12, &close_edit, closed));
        }
        let order = NavigationOrder {
            repository: repository.clone(),
            items: vec![NavigationItem::Worktree("/repo/worktree".into())],
        };
        drop(app.apply_changed_edge(
            11,
            &ModelEdit::ResetNavigation {
                repository: repository.clone(),
            },
            EdgeChanges {
                effects: EditEffects {
                    navigation_orders: vec![order],
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        assert!(app.workspace_model.project(&repository).is_some());
        assert!(
            app.workspace_model.navigation_orders.is_empty(),
            "a close's implicit order deletion fences a delayed write even when parent reopening overtook it"
        );
    }
}

#[test]
fn publisher_waits_for_observer_identity_and_acknowledges_every_baseline() {
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let old = registry(vec![shared(channel, &repository, "Old", 0)]);
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: old.clone(),
            closed: vec![],
        }),
    );
    let mut replacement = old.clone();
    replacement.identity = uuid::Uuid::new_v4();
    replacement.channels[0].title = "Replacement".into();
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    drop(
        app.apply_workspace_model_update(ModelUpdate::PublisherConnected {
            identity: replacement.identity,
            ready,
        }),
    );
    assert!(
        !waiting.recv().unwrap(),
        "no edit can be drained before the observer establishes the registry"
    );
    assert_eq!(app.workspace_model.identity, old.identity);
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: replacement.clone(),
            closed: vec![],
        }),
    );
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    let mut older = replacement.clone();
    older.sequence = 0;
    drop(
        app.apply_workspace_model_update(ModelUpdate::PublisherConnected {
            identity: older.identity,
            ready,
        }),
    );
    assert!(
        waiting.recv().unwrap(),
        "same-registry readiness is acknowledged even when its stale snapshot is ignored"
    );
    let expected = app.workspace_model.clone();
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    drop(
        app.apply_workspace_model_update(ModelUpdate::PublisherConnected {
            identity: old.identity,
            ready,
        }),
    );
    assert!(!waiting.recv().unwrap());
    drop(app.apply_workspace_model_update(ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: old.identity,
            sequence: 900,
            effects: EditEffects::default(),
        },
        edit: ModelEdit::AgentsChanged,
        views: ViewChanges::default(),
    }));
    assert_eq!(
        app.workspace_model, expected,
        "a receipt already in flight from the superseded registry cannot mutate the replacement"
    );
}

#[test]
fn delayed_observer_edge_cannot_mutate_a_replacement_registry() {
    use crate::workspace_model::views::{Scope, View};
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let card = CardId::new();
    let original = registry(vec![shared(channel, &repository, "Old registry", 0)]);
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: original.clone(),
            closed: vec![],
        }),
    );
    let mut replacement = original.clone();
    replacement.identity = uuid::Uuid::new_v4();
    replacement.channels[0].title = "Replacement registry".into();
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model: replacement.clone(),
            closed: vec![],
        }),
    );
    let expected = app.workspace_model.clone();
    drop(app.apply_changed_edge(
        900,
        &ModelEdit::AgentsChanged,
        EdgeChanges {
            identity: Some(original.identity),
            views: ViewChanges {
                sequence: 900,
                views: vec![View {
                    revision: 900,
                    ..View::empty(Scope::Channel(channel))
                }],
                ..Default::default()
            },
            effects: EditEffects {
                channels: original.channels,
                closed: vec![card],
                ..Default::default()
            },
        },
    ));
    assert_eq!(app.workspace_model, expected);
    assert!(!app.shared_views.closed.contains(&card));
}

#[test]
fn a_read_can_refresh_only_the_registry_joined_by_the_observer() {
    let (mut app, _, repository) = app_with_project();
    let channel = ChannelId::new();
    let original = registry(vec![shared(channel, &repository, "Original", 0)]);
    let (task, changed) =
        app.apply_workspace_model_update_effect(ModelUpdate::Read(original.clone()));
    drop(task);
    assert!(!changed);
    assert_eq!(app.workspace_model.identity, NO_REGISTRY);

    drop(app.apply_workspace_model_update(connected(original.clone())));
    let mut replacement = registry(vec![shared(channel, &repository, "Replacement", 0)]);
    replacement.sequence = 8;
    drop(app.apply_workspace_model_update(connected(replacement.clone())));

    let mut delayed = original;
    delayed.sequence = 900;
    delayed.closed_projects.push(repository);
    let (task, changed) = app.apply_workspace_model_update_effect(ModelUpdate::Read(delayed));
    drop(task);
    assert!(!changed);
    assert_eq!(app.workspace_model.identity, replacement.identity);
    assert_eq!(
        app.durable.workspace_model_identity,
        Some(replacement.identity)
    );
    assert_eq!(app.shared_views.snapshot_sequence, 8);
    assert_eq!(
        app.workspace_model.channel(channel).unwrap().title,
        "Replacement"
    );

    let (task, changed) =
        app.apply_workspace_model_update_effect(ModelUpdate::Read(replacement.clone()));
    drop(task);
    assert!(
        changed,
        "an equal refresh can settle optimistic local state"
    );

    replacement.sequence = 9;
    replacement.channels[0].title = "Same registry refresh".into();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(replacement)));
    assert_eq!(app.shared_views.snapshot_sequence, 9);
    assert_eq!(
        app.workspace_model.channel(channel).unwrap().title,
        "Same registry refresh"
    );
}

#[test]
fn headless_execution_adopts_exact_target_without_stealing_focus_or_resurrecting_tombstones() {
    use crate::agent::Provider;
    use crate::agent_execution::{Agent, HostedSession, Origin, Spec, Surface, Target};
    let (mut app, project, repository) = app_with_project();
    let active = ChannelId::new();
    let target = ChannelId::new();
    let focus = app.workspace.focused();
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(local(active, project, "Active", 0));
    durable
        .channels
        .push(local(target, project, "Execution", 1));
    durable.active_channel = Some(active);
    let session = crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        proof: Some(crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("execution-host"),
            boot_id: crate::model::BootId::new("execution-boot"),
            host_incarnation: crate::model::HostIncarnation::new("execution-incarnation"),
        }),
        terminal: None,
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            session_id: None,
            recipe: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/repo/worktree"),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            draft_model: None,
        },
    };
    let mut agent = Agent {
        name: None,
        id: crate::model::AgentId::new(),
        origin: Origin::User,
        spec: Spec {
            provider: Provider::Claude,
            account: None,
            target: Target {
                repository,
                directory: PathBuf::from("/repo/worktree"),
                placement: Some(crate::agent_execution::Placement::Channel(target)),
            },
            surface: Surface::Chat,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: crate::agent_execution::Placement::Channel(target),
        session: Some(HostedSession::Chat(session.clone())),
        console: None,
        created_ms: 0,
        closed: false,
    };
    let card = CardId::from_uuid(agent.id.as_uuid());
    let mut scheduled = agent.clone();
    scheduled.origin = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    app.workspace_model = registry(vec![
        shared(active, &agent.spec.target.repository, "Active", 0),
        shared(target, &agent.spec.target.repository, "Execution", 1),
    ])
    .into();
    app.workspace_model.agents.push(scheduled);
    drop(app.reconcile_workspace_model());
    assert!(
        !app.durable
            .cards
            .iter()
            .any(|candidate| candidate.id == card),
        "model refresh must not mount scheduled history or its live actor"
    );
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_some());
    assert!(
        app.chat_start_pending(card),
        "even an unnamed accepted conversation in a hidden channel attaches to its proven actor"
    );
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert_eq!(app.durable.active_channel, Some(active));
    assert_eq!(app.workspace.focused(), focus);
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == target)
            .unwrap()
            .cards,
        vec![card]
    );
    assert_eq!(
        app.durable.card_scopes.get(&card),
        Some(&PathBuf::from("/repo/worktree"))
    );
    assert!(
        matches!(&app.durable.cards.iter().find(|entry| entry.id == card).unwrap().kind, CardKind::Chat(actual) if actual == &session)
    );
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_none());
    Arc::make_mut(&mut app.durable)
        .cards
        .iter_mut()
        .find(|entry| entry.id == card)
        .unwrap()
        .existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("user closed".into()),
        },
    };
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_none());
    assert_eq!(
        app.durable
            .cards
            .iter()
            .filter(|entry| entry.id == card)
            .count(),
        1
    );
    agent.id = crate::model::AgentId::new();
    agent.spec.surface = Surface::Terminal;
    assert!(
        app.adopt_execution_agent(&agent).is_none(),
        "wait for the exact paired console descriptor"
    );
}

fn managed_display_fixture() -> (
    Cagents,
    crate::agent_execution::Agent,
    crate::workspace_model::views::Pane,
    ChannelId,
) {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    let (mut app, project, repository) = app_with_project();
    let original = ChannelId::new();
    let destination = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .channels
        .push(local(original, project, "Original", 0));
    durable
        .channels
        .push(local(destination, project, "Current", 1));
    let CardKind::Terminal(mut console) = super::super::tests::terminal_card_state().kind else {
        unreachable!()
    };
    console.launch.working_directory = "/repo".into();
    console.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("managed-display"),
        boot_id: crate::model::BootId::new("managed-display"),
        host_incarnation: crate::model::HostIncarnation::new("managed-display"),
    };
    let placement = Placement::Channel(original);
    let agent = Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: "/repo".into(),
                placement: Some(placement.clone()),
            },
            surface: Surface::Terminal,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement,
        session: Some(HostedSession::Terminal(console.clone())),
        console: Some(console.clone()),
        created_ms: 0,
        closed: false,
    };
    let pane = crate::workspace_model::views::Pane {
        id: CardId::from_uuid(agent.id.as_uuid()),
        title: "Current managed title".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.6,
        kind: CardKind::Terminal(console),
        scope: Some("/repo".into()),
    };
    app.workspace_model = registry(vec![
        shared(original, &repository, "Original", 0),
        shared(destination, &repository, "Current", 1),
    ])
    .into();
    let mut source = crate::workspace_model::views::View::empty(original);
    source.retired.push(pane.id);
    app.workspace_model.views = vec![
        source,
        crate::workspace_model::views::View {
            scope: Placement::Channel(destination),
            revision: 9,
            panes: vec![pane.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        },
    ];
    app.workspace_model.agents.push(agent.clone());
    app.chrome_ui
        .agent_labels
        .insert(agent.id, pane.title.clone());
    (app, agent, pane, destination)
}

/// An agent started elsewhere fills the empty channel in front while someone
/// types in the sidebar's search, and what they type goes on there.
#[test]
fn an_agent_arriving_in_an_empty_channel_leaves_the_keyboard_where_it_is() {
    let (mut app, agent, pane, destination) = managed_display_fixture();
    app.workspace = Workspace::default();
    app.workspace.resize_viewport(1100.0);
    Arc::make_mut(&mut app.durable).active_channel = Some(destination);
    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.update(Message::FocusProjectSearch);
    let arrived = window.app.adopt_execution_agent(&agent).unwrap();
    window.run_operations(arrived);
    assert_eq!(window.app.workspace.focused(), Some(pane.id));
    assert_eq!(window.focused(), Some(crate::sidebar::search_focus_id()));
}

fn unloaded_chat_label_fixture() -> (
    Cagents,
    crate::agent_execution::Agent,
    crate::workspace_model::views::Pane,
    ChannelId,
) {
    use crate::agent_execution::{HostedSession, Surface};
    let (mut app, mut agent, mut pane, destination) = managed_display_fixture();
    let CardKind::Terminal(console) = pane.kind else {
        unreachable!()
    };
    let session = crate::chat::Session {
        id: console.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: console.launch,
            session_id: None,
            draft_model: None,
        },
        proof: Some(crate::model::HostSessionProof {
            host_session_id: "labels-host".into(),
            boot_id: "labels-boot".into(),
            host_incarnation: "labels-owner".into(),
        }),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    agent.name = Some("reviewer".into());
    agent.spec.surface = Surface::Chat;
    agent.session = Some(HostedSession::Chat(session.clone()));
    agent.console = None;
    agent.placement = crate::agent_execution::Placement::Channel(destination);
    for channel in &mut Arc::make_mut(&mut app.durable).channels {
        if channel.id == destination {
            channel.title_source = crate::model::ChannelTitleSource::Prompt;
        }
    }
    for channel in &mut app.workspace_model.channels {
        if channel.id == destination {
            channel.title_source = crate::model::ChannelTitleSource::Prompt;
        }
    }
    app.workspace_model.agents = vec![agent.clone()];
    app.workspace_model.views.clear();
    app.chrome_ui.agent_labels.clear();
    pane.kind = CardKind::Chat(session);
    (app, agent, pane, destination)
}

/// Nothing publishes a pane for an agent started from a shell. Every window
/// gives it a row in its channel once the daemon lists it, so one that waits
/// for the person is found from the sidebar.
#[test]
fn an_agent_started_from_a_shell_has_a_row_that_next_decision_opens() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::agent_execution::Origin;
    use crate::chat::{Request, RequestKind, Snapshot};

    let (mut app, agent, pane, destination) = unloaded_chat_label_fixture();
    assert_eq!(agent.origin, Origin::User);
    let elsewhere = agent.spec.target.channel().unwrap();
    app.workspace = Workspace::default();
    app.workspace.resize_viewport(1100.0);
    Arc::make_mut(&mut app.durable).active_channel = Some(elsewhere);
    let _published = intercept_publishes(&mut app);
    let mut model = std::mem::take(&mut app.workspace_model).into_model();
    model.agents.clear();
    drop(app.apply_workspace_model_update(connected(model.clone())));
    assert!(app.card_state(pane.id).is_none());

    model.sequence += 1;
    model.agents.push(agent.clone());
    drop(
        app.apply_workspace_model_update(ModelUpdate::AgentLabels(vec![(
            agent.id,
            pane.title.clone(),
        )])),
    );
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
    let row = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == destination)
        .unwrap();
    assert_eq!(row.cards, [pane.id]);
    assert_eq!(app.durable.active_channel, Some(elsewhere));

    let ready = super::super::chat_ui::ready_message_for_pending_switch(
        &app,
        pane.id,
        Snapshot {
            ready: true,
            requests: vec![Request {
                kind: RequestKind::Question,
                id: "which".into(),
                title: "Which one?".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
                subject: None,
            }],
            ..Default::default()
        },
    );
    drop(app.update(ready));
    app.observe_agent_activity_for_card(
        pane.id,
        Some(Activity::new(Provider::Claude, ActivityState::Question)),
    );
    app.sync_decision_inbox_summary();
    assert_eq!(app.sidebar_state.decisions().pending, 1);
    assert!(app.sidebar_state.card_attention(pane.id).waits_on_user());

    drop(app.open_next_decision());
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(app.workspace.focused(), Some(pane.id));
}

#[test]
fn an_automation_pane_in_the_shared_view_appears_once_without_changing_focus() {
    use crate::agent_execution::Origin;
    use crate::workspace_model::views::{Scope, View};

    for already_connected in [false, true] {
        let (mut app, mut agent, pane, destination) = unloaded_chat_label_fixture();
        agent.origin = Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        let active = agent.spec.target.channel().unwrap();
        Arc::make_mut(&mut app.durable).active_channel = Some(active);
        let focus = app.workspace.focused();
        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent];
        if already_connected {
            drop(app.apply_workspace_model_update(connected(model.clone())));
            assert!(app.card_state(pane.id).is_none());
        }

        model.sequence += 1;
        model.views.push(View {
            revision: 1,
            panes: vec![pane.clone()],
            ..View::empty(Scope::Channel(destination))
        });
        let update = if already_connected {
            ModelUpdate::Read(model.clone())
        } else {
            connected(model.clone())
        };
        drop(app.apply_workspace_model_update(update));
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));

        assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
        let channel = app
            .durable
            .channels
            .iter()
            .find(|row| row.id == destination)
            .unwrap();
        assert_eq!(channel.cards, vec![pane.id]);
        assert_eq!(app.durable.active_channel, Some(active));
        assert_eq!(app.workspace.focused(), focus);
    }
}

#[test]
fn an_automation_arriving_in_the_selected_channel_preserves_keyboard_focus() {
    use crate::workspace_model::views::{Scope, View};

    for composer in [None, Some(""), Some("Unsent work")] {
        let (mut app, mut agent, pane, destination) = unloaded_chat_label_fixture();
        agent.origin = crate::agent_execution::Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        app.workspace = Workspace::default();
        app.workspace.resize_viewport(1100.0);
        app.active_workspace = Some("/repo".into());
        let durable = Arc::make_mut(&mut app.durable);
        durable.active_channel = Some(destination);
        durable.focused = None;
        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent];
        model.views.push(View::empty(Scope::Channel(destination)));
        drop(app.apply_workspace_model_update(connected(model.clone())));
        let composer = composer.map(|draft| {
            drop(app.add_default_pane(
                "/repo".into(),
                settings::DefaultPane::NativeChat,
                TerminalStartIntent::Background,
            ));
            let card = app.workspace.focused().unwrap();
            assert!(app.chat_is_unused_default(card));
            if !draft.is_empty() {
                let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
                    panic!("expected the default composer");
                };
                let target = runtime.target;
                drop(app.handle_chat_ui(super::super::chat_ui::Action::Composer(
                    target,
                    iced::widget::text_editor::Action::Edit(
                        iced::widget::text_editor::Edit::Paste(Arc::new(draft.into())),
                    ),
                )));
            }
            (card, draft)
        });
        // The sidebar search receives the keyboard before this model edge.
        // Any focus debt created here would pull it into the loading chat.
        app.input_focus.keyboard_owed = None;
        app.workspace.take_widget_focus_request();
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes.push(pane.clone());
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));

        if let Some((composer, draft)) = composer.filter(|(_, draft)| !draft.is_empty()) {
            assert_eq!(app.workspace.focused(), Some(composer));
            assert_eq!(app.chat_composer_text(composer).as_deref(), Some(draft));
            assert!(app.workspace.card(pane.id).is_some());
        } else {
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), [pane.id]);
            assert_eq!(app.workspace.focused(), Some(pane.id));
        }
        assert_eq!(app.workspace.take_widget_focus_request(), None);
        assert_eq!(app.input_focus.keyboard_owed, None);
    }
}

#[test]
fn a_passive_automation_replacement_keeps_its_slot_without_moving_keyboard_focus() {
    use crate::agent_execution::{HostedSession, Origin};
    use crate::workspace_model::views::{Scope, View};

    let (mut app, mut previous, previous_pane, destination) = unloaded_chat_label_fixture();
    previous.origin = Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let another_pane = |origin, title: &str| {
        let mut agent = previous.clone();
        agent.id = crate::model::AgentId::new();
        agent.origin = origin;
        let Some(HostedSession::Chat(session)) = agent.session.as_mut() else {
            unreachable!()
        };
        session.id = crate::model::TerminalId::new();
        let mut pane = previous_pane.clone();
        pane.id = CardId::from_uuid(agent.id.as_uuid());
        pane.title = title.into();
        pane.kind = CardKind::Chat(session.clone());
        (agent, pane)
    };
    let (next, next_pane) = another_pane(previous.origin.clone(), "Later run");
    let (other, other_pane) = another_pane(Origin::User, "Other conversation");
    for (agent, pane) in [
        (&previous, &previous_pane),
        (&next, &next_pane),
        (&other, &other_pane),
    ] {
        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
    }
    app.workspace = Workspace::default();
    app.workspace.resize_viewport(1100.0);
    Arc::make_mut(&mut app.durable).active_channel = Some(destination);
    let mut model = std::mem::take(&mut app.workspace_model).into_model();
    model.agents = vec![previous, other];
    model.views.push(View {
        revision: 1,
        panes: vec![previous_pane.clone(), other_pane.clone()],
        ..View::empty(Scope::Channel(destination))
    });
    drop(app.apply_workspace_model_update(connected(model.clone())));
    assert_eq!(app.workspace.focused(), Some(previous_pane.id));
    assert!(app.shared_views.attached.contains(&previous_pane.id));
    app.input_focus.keyboard_owed = None;
    app.workspace.take_widget_focus_request();

    model.sequence += 1;
    model.agents = vec![next, model.agents.pop().unwrap()];
    model.views[0].revision += 1;
    model.views[0].panes[0] = next_pane.clone();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));

    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [next_pane.id, other_pane.id]
    );
    assert_eq!(app.workspace.focused(), Some(next_pane.id));
    assert!(app.card_state(previous_pane.id).is_none());
    assert_eq!(app.workspace.take_widget_focus_request(), None);
    assert_eq!(app.input_focus.keyboard_owed, None);
}

#[test]
fn automation_replacements_keep_window_state_bounded() {
    use crate::agent_execution::HostedSession;

    let (mut app, baseline, mut previous_pane, _) = mounted_automation_chat();
    let mut previous_agent = baseline.agents[0].clone();
    let mut view = baseline.views[0].clone();
    for sequence in (baseline.sequence + 1)..=(baseline.sequence + 24) {
        let mut agent = previous_agent.clone();
        agent.id = crate::model::AgentId::new();
        let Some(HostedSession::Chat(session)) = agent.session.as_mut() else {
            unreachable!("the fixture represents an automation chat");
        };
        session.id = crate::model::TerminalId::new();
        let mut pane = previous_pane.clone();
        pane.id = CardId::from_uuid(agent.id.as_uuid());
        pane.kind = CardKind::Chat(session.clone());
        view.revision += 1;
        view.panes = vec![pane.clone()];
        drop(
            app.apply_workspace_model_update(ModelUpdate::AgentLabels(vec![(
                agent.id,
                pane.title.clone(),
            )])),
        );
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges {
                identity: Some(baseline.identity),
                views: ViewChanges {
                    sequence,
                    views: vec![view.clone()],
                    ..Default::default()
                },
                effects: EditEffects {
                    agents: vec![agent.clone()],
                    removed_agents: vec![previous_agent.id],
                    ..Default::default()
                },
            },
        }));
        assert_eq!(app.workspace_model.agents, [agent.clone()]);
        assert!(app.card_state(previous_pane.id).is_none());
        assert!(app.card_state(pane.id).is_some());
        assert_eq!(app.chrome_ui.agent_labels.len(), 1);
        assert_eq!(app.chrome_ui.agent_title_sources.len(), 1);
        assert!(app.withdrawn_automation_agent(previous_pane.id).is_none());
        assert_eq!(
            app.shared_views
                .metadata_revisions
                .keys()
                .filter(|key| matches!(key, MetadataKey::Agent(_)))
                .count(),
            1
        );
        previous_agent = agent;
        previous_pane = pane;
    }
    // A full read can finish after the observer delivered a replacement.
    drop(app.apply_workspace_model_update(ModelUpdate::Read(baseline)));
    assert_eq!(app.workspace_model.agents, [previous_agent]);
    assert!(app.card_state(previous_pane.id).is_some());
}

#[test]
fn a_saved_automation_title_that_normalizes_to_empty_uses_a_pane_title() {
    use crate::workspace_model::views::{Scope, View};

    for active in [true, false] {
        let (mut app, mut agent, mut pane, destination) = unloaded_chat_label_fixture();
        agent.origin = crate::agent_execution::Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        pane.title = "\u{200e}".into();
        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        app.workspace = Workspace::default();
        if active {
            Arc::make_mut(&mut app.durable).active_channel = Some(destination);
        }
        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent];
        model.views.push(View {
            revision: 1,
            panes: vec![pane.clone()],
            ..View::empty(Scope::Channel(destination))
        });

        drop(app.apply_workspace_model_update(connected(model)));
        let stored = app.card_state(pane.id).unwrap();
        assert_eq!(stored.title, "Automation");
        assert_eq!(app.card_display_title(stored), "Automation");
        if !active {
            assert!(app.workspace.card(pane.id).is_none());
            drop(app.navigate_to_channel(destination));
        }

        assert_eq!(
            app.workspace.card(pane.id).unwrap().accessible_name,
            "Automation"
        );
    }
}

pub(in crate::app) fn mounted_automation_chat() -> (
    Cagents,
    crate::workspace_model::WorkspaceModel,
    crate::workspace_model::views::Pane,
    ChannelId,
) {
    use crate::workspace_model::views::{Scope, View};

    let (mut app, mut agent, mut pane, destination) = unloaded_chat_label_fixture();
    agent.origin = crate::agent_execution::Origin::Automation {
        id: uuid::Uuid::new_v4(),
    };
    let CardKind::Chat(session) = &mut pane.kind else {
        unreachable!("the fixture represents a chat");
    };
    session.proof = Some(crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-incarnation".into(),
    });
    session.launch.session_id = Some("automation-thread".into());
    agent.session = Some(crate::agent_execution::HostedSession::Chat(session.clone()));
    app.chrome_ui
        .agent_labels
        .insert(agent.id, pane.title.clone());
    app.workspace = Workspace::default();
    app.workspace.resize_viewport(1100.0);
    Arc::make_mut(&mut app.durable).active_channel = Some(destination);
    let mut model = std::mem::take(&mut app.workspace_model).into_model();
    model.agents = vec![agent];
    model.views.push(View {
        revision: 1,
        panes: vec![pane.clone()],
        ..View::empty(Scope::Channel(destination))
    });
    drop(app.apply_workspace_model_update(connected(model.clone())));
    assert!(app.shared_views.attached.contains(&pane.id));
    assert!(app.cards.contains_key(&pane.id));

    let ready = super::super::chat_ui::ready_message_for_pending_switch(
        &app,
        pane.id,
        crate::chat::Snapshot {
            ready: true,
            ..Default::default()
        },
    );
    drop(app.update(ready));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
        panic!("expected the automation chat to attach");
    };
    assert_eq!(pane.kind, CardKind::Chat(runtime.session.clone()));
    assert!(!app.chat_start_pending(pane.id));
    (app, model, pane, destination)
}

#[test]
fn an_automatic_pane_can_disappear_for_a_headless_run_and_reopen_later() {
    use crate::workspace_model::views::Scope;

    let (mut app, mut model, pane, destination) = mounted_automation_chat();
    let restored_state = app.persistent_workspace();
    // A newer canonical view withdraws the automatic presentation without a
    // user close. The same agent and its exact conversation are still live.
    model.sequence += 1;
    model.views[0].revision = 3;
    model.views[0].panes.clear();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    assert!(app.card_state(pane.id).is_none());
    assert!(!app.cards.contains_key(&pane.id));
    assert!(!app.shared_views.attached.contains(&pane.id));
    assert!(!app.shared_views.closed.contains(&pane.id));
    assert!(!app.chat_start_pending(pane.id));

    let mut restored = super::super::tests::context_inspector_test_app(false);
    restored.durable = restored_state;
    restored.sidebar_model = app.sidebar_model.clone();
    restored.workspace = Cagents::rebuild_workspace(&restored.durable);
    restored.chat_ui = super::super::chat_ui::State::for_workspace(&restored.durable);
    restored.shared_views = super::super::shared_views::State::for_workspace(&restored.durable);
    let published = intercept_publishes(&mut restored);
    assert!(restored.shared_views.attached.contains(&pane.id));
    drop(restored.initialize_runtimes());
    assert!(!restored.chat_start_pending(pane.id));
    assert!(restored.chat_awaiting_admission(pane.id));
    drop(restored.apply_workspace_model_update(connected(model.clone())));
    assert!(restored.card_state(pane.id).is_none());
    assert!(!restored.cards.contains_key(&pane.id));
    assert!(!restored.chat_start_pending(pane.id));
    assert!(
        !restored
            .durable
            .pending_chat_admissions
            .contains_key(&pane.id)
    );
    assert!(!restored.durable.kept_chat_drafts.contains_key(&pane.id));
    assert!(
        restored
            .shared_views
            .scope_settled(&Scope::Channel(destination))
    );
    assert!(drain(&published).iter().all(|edit| match edit {
        ModelEdit::SeedView { panes, .. } => panes.iter().all(|saved| saved.id != pane.id),
        ModelEdit::ChangeView { change, .. } => change.pane_id() != pane.id,
        _ => true,
    }));

    let hidden = app.persistent_workspace();
    let directory = tempfile::tempdir().unwrap();
    let store = crate::persistence::StateStore::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("labels-boot"),
    )
    .unwrap();
    store
        .save_workspace(
            &hidden,
            crate::persistence::SnapshotBase {
                workspace: 0,
                cards: &Default::default(),
            },
        )
        .unwrap();
    let loaded = store.load_workspace(hidden.id, None).unwrap().unwrap();
    assert!(!loaded.kept_chat_drafts.contains_key(&pane.id));
    app = restored;
    app.durable = Arc::new(loaded);
    drop(app.apply_workspace_model_update(connected(model.clone())));
    assert!(app.card_state(pane.id).is_none());
    model.sequence += 1;
    model.views[0].revision = 4;
    model.views[0].panes.push(pane.clone());
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
    assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), [pane.id]);
    let ready = super::super::chat_ui::ready_message_for_pending_switch(
        &app,
        pane.id,
        crate::chat::Snapshot {
            ready: true,
            ..Default::default()
        },
    );
    drop(app.update(ready));
    assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(""));
}

#[test]
fn an_earlier_run_opened_again_keeps_what_was_typed_over_restarts() {
    for restarted in [false, true] {
        let (mut app, mut model, pane, _) = mounted_automation_chat();
        let agent = model.agents[0].clone();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::persistence::StateStore::open(
            directory.path().join("window.sqlite3"),
            crate::model::BootId::new("labels-boot"),
        )
        .unwrap();
        let save = |app: &mut Cagents| {
            let state = app.persistent_workspace();
            let base = store.stored_generations(state.id).unwrap();
            let commit = store
                .save_workspace(
                    &state,
                    crate::persistence::SnapshotBase {
                        workspace: base.workspace,
                        cards: &base.cards,
                    },
                )
                .unwrap();
            assert!(commit.refused.is_empty(), "{:?}", commit.refused);
            store.load_workspace(state.id, None).unwrap().unwrap()
        };
        save(&mut app);

        // The next run takes the pane's place, which nobody asked to close.
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes.clear();
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        assert!(app.card_state(pane.id).is_none());
        let withdrawn = save(&mut app);

        if restarted {
            let mut restored = super::super::tests::context_inspector_test_app(false);
            restored.durable = Arc::new(withdrawn);
            restored.sidebar_model = app.sidebar_model.clone();
            restored.workspace = Cagents::rebuild_workspace(&restored.durable);
            restored.chat_ui = super::super::chat_ui::State::for_workspace(&restored.durable);
            restored.shared_views =
                super::super::shared_views::State::for_workspace(&restored.durable);
            drop(restored.initialize_runtimes());
            drop(restored.apply_workspace_model_update(connected(model)));
            assert!(
                restored
                    .card_state(pane.id)
                    .is_some_and(|card| !card.existence.is_open()),
                "storage records the absence, and nothing reopens the pane unasked"
            );
            app = restored;
        }

        app.status = None;
        assert!(app.open_agent_pane(&agent, "").is_some());
        assert!(app.status.is_none(), "the person never closed it");
        app.chat_ui =
            super::super::chat_ui::State::with_drafts(std::collections::HashMap::from([(
                pane.id,
                "send this back".to_owned(),
            )]));
        let saved = save(&mut app);
        let cards: Vec<_> = saved
            .cards
            .iter()
            .filter(|card| card.id == pane.id)
            .collect();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].existence.is_open());
        assert_eq!(saved.chat_drafts[&pane.id], "send this back");
    }
}

#[test]
fn a_closed_automation_terminal_reopened_as_a_chat_keeps_unsent_text_across_restart() {
    use crate::workspace_model::views::{Scope, View};

    let timeout = Duration::from_secs(5);
    for restarted_before_wait in [false, true] {
        let (mut app, mut agent, mut pane, destination) = unloaded_chat_label_fixture();
        agent.origin = crate::agent_execution::Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        agent.spec.surface = crate::agent_execution::Surface::Terminal;
        let CardKind::Chat(mut chat) = pane.kind.clone() else {
            unreachable!("the fixture represents a chat");
        };
        let proof = crate::model::HostSessionProof {
            host_session_id: "fixture-host".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "fixture-incarnation".into(),
        };
        chat.id = TerminalId::new();
        chat.proof = Some(proof.clone());
        chat.launch.session_id = Some("automation-thread".into());
        chat.terminal = None;
        let CardKind::Terminal(mut console) = super::super::tests::terminal_card_state().kind
        else {
            unreachable!("the fixture represents a terminal");
        };
        console.launch.program = "/fixture/bin/cagents".into();
        console.launch.arguments = vec!["agent".into(), "console".into(), agent.id.to_string()];
        console.launch.working_directory = "/repo".into();
        console.continuity = TerminalContinuity::Live {
            host_session_id: proof.host_session_id.clone(),
            boot_id: proof.boot_id.clone(),
            host_incarnation: proof.host_incarnation.clone(),
        };
        agent.session = Some(crate::agent_execution::HostedSession::Chat(chat.clone()));
        agent.console = Some(console.clone());
        pane.kind = CardKind::Terminal(console);

        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        app.workspace = Workspace::default();
        app.workspace.resize_viewport(1100.0);
        Arc::make_mut(&mut app.durable).active_channel = Some(destination);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("window.sqlite3");
        let boot_id = crate::model::BootId::new("terminal-to-chat");
        let (writer, _) = crate::session::SessionRuntime::open(&path, boot_id.clone()).unwrap();
        app.session = Some(writer);

        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent];
        model.views.push(View {
            revision: 1,
            panes: vec![pane.clone()],
            ..View::empty(Scope::Channel(destination))
        });
        drop(app.apply_workspace_model_update(connected(model.clone())));
        assert!(matches!(
            app.card_state(pane.id).map(|card| &card.kind),
            Some(CardKind::Terminal(_))
        ));
        app.persist();
        app.session.as_ref().unwrap().flush(timeout).unwrap();

        // The person closes the automation agent's terminal pane explicitly.
        if let Some(card) = app.card_state_mut(pane.id) {
            card.existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("closed by user".into()),
                },
            };
        }
        for channel in &mut Arc::make_mut(&mut app.durable).channels {
            channel.cards.retain(|id| *id != pane.id);
            if channel.focused == Some(pane.id) {
                channel.focused = channel.cards.first().copied();
            }
        }
        app.cards.remove(&pane.id);
        let _ = app
            .workspace
            .remove_cards(&std::collections::HashSet::from([pane.id]));
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes.clear();
        model.views[0].retired.push(pane.id);
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        app.persist();
        app.session.as_ref().unwrap().flush(timeout).unwrap();

        let stored_closed = app
            .session
            .as_ref()
            .unwrap()
            .operation_store()
            .load_workspace(app.durable.id, None)
            .unwrap()
            .unwrap();
        let closed_card = stored_closed
            .cards
            .iter()
            .find(|card| card.id == pane.id)
            .expect("closed terminal persisted");
        assert!(matches!(closed_card.kind, CardKind::Terminal(_)));
        assert!(!closed_card.existence.is_open());
        assert!(!cagents_window_store::card_may_return_as_chat(closed_card));

        if restarted_before_wait {
            app.session.take().unwrap().shutdown();
            let (reopened_writer, loaded) =
                crate::session::SessionRuntime::open(&path, boot_id.clone()).unwrap();
            let mut restored = super::super::tests::context_inspector_test_app(false);
            restored.durable = Arc::new(loaded.expect("closed workspace reloads"));
            restored.sidebar_model = app.sidebar_model.clone();
            restored.workspace = Cagents::rebuild_workspace(&restored.durable);
            restored.chat_ui = super::super::chat_ui::State::for_workspace(&restored.durable);
            restored.shared_views =
                super::super::shared_views::State::for_workspace(&restored.durable);
            drop(restored.initialize_runtimes());
            restored.session = Some(reopened_writer);
            drop(restored.apply_workspace_model_update(connected(model.clone())));
            assert!(restored.card_state(pane.id).is_some_and(|card| {
                !card.existence.is_open() && !cagents_window_store::card_may_return_as_chat(card)
            }));
            app = restored;
        }

        // The automation switches to the background with the same agent
        // (console unbound) and waits for an answer, showing its conversation
        // as a chat in the closed pane's place.
        model.agents[0].console = None;
        model.agents[0].session = Some(crate::agent_execution::HostedSession::Chat(chat.clone()));
        let mut chat_pane = pane.clone();
        chat_pane.kind = CardKind::Chat(chat.clone());
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].retired.clear();
        model.views[0].panes = vec![chat_pane];
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));

        let reopened = app
            .card_state(pane.id)
            .expect("waiting automation chat opens in place");
        assert!(reopened.existence.is_open());
        assert_eq!(reopened.kind, CardKind::Chat(chat.clone()));

        // Type unsent text without sending, persist, and restart.
        app.chat_ui =
            super::super::chat_ui::State::with_drafts(std::collections::HashMap::from([(
                pane.id,
                "unsent answer to waiting automation".to_owned(),
            )]));
        app.persist();
        app.session.as_ref().unwrap().flush(timeout).unwrap();
        assert_eq!(app.session.as_ref().unwrap().last_error(), None);
        app.session.take().unwrap().shutdown();

        let (mut reopened_session, restored) =
            crate::session::SessionRuntime::open(&path, boot_id).unwrap();
        let restored = restored.expect("reopened workspace");
        let cards: Vec<_> = restored
            .cards
            .iter()
            .filter(|card| card.id == pane.id)
            .collect();
        assert_eq!(cards.len(), 1);
        assert!(cards[0].existence.is_open());
        assert_eq!(cards[0].kind, CardKind::Chat(chat));
        assert_eq!(
            restored.chat_drafts.get(&pane.id).map(String::as_str),
            Some("unsent answer to waiting automation")
        );
        reopened_session.shutdown();
    }
}

#[test]
fn a_locally_closed_chat_transferred_back_to_a_prior_channel_stays_closed() {
    use crate::workspace_model::views::{Change, Scope, View};

    for split_reads in [false, true] {
        let (mut app, mut agent, mut pane, channel_b) = unloaded_chat_label_fixture();
        let channel_a = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id != channel_b)
            .expect("fixture has two channels")
            .id;
        let CardKind::Chat(mut chat) = pane.kind.clone() else {
            unreachable!("the fixture represents a chat");
        };
        chat.proof = Some(crate::model::HostSessionProof {
            host_session_id: "transfer-host".into(),
            boot_id: "transfer-boot".into(),
            host_incarnation: "transfer-incarnation".into(),
        });
        chat.launch.session_id = Some("transfer-thread".into());
        pane.kind = CardKind::Chat(chat.clone());
        agent.session = Some(crate::agent_execution::HostedSession::Chat(chat));
        agent.placement = crate::agent_execution::Placement::Channel(channel_b);

        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        app.workspace = Workspace::default();
        app.workspace.resize_viewport(1100.0);
        Arc::make_mut(&mut app.durable).active_channel = Some(channel_b);

        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent];
        // The pane previously moved A -> B, leaving A with pane.id retired.
        model.views = vec![
            View {
                revision: 1,
                panes: vec![],
                retired: vec![pane.id],
                ..View::empty(Scope::Channel(channel_a))
            },
            View {
                revision: 1,
                panes: vec![pane.clone()],
                retired: vec![],
                ..View::empty(Scope::Channel(channel_b))
            },
        ];
        drop(app.apply_workspace_model_update(connected(model.clone())));
        assert!(
            app.card_state(pane.id)
                .is_some_and(|card| card.existence.is_open())
        );

        // Window 1 explicitly closes the pane locally while the daemon keeps
        // it open in channel B ("closed here, kept elsewhere").
        if let Some(card) = app.card_state_mut(pane.id) {
            card.existence = Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("closed by user".into()),
                },
            };
        }
        for channel in &mut Arc::make_mut(&mut app.durable).channels {
            channel.cards.retain(|id| *id != pane.id);
            if channel.focused == Some(pane.id) {
                channel.focused = channel.cards.first().copied();
            }
        }
        app.cards.remove(&pane.id);
        let _ = app
            .workspace
            .remove_cards(&std::collections::HashSet::from([pane.id]));
        assert!(!app.shared_views.closed.contains(&pane.id));

        // Another client transfers the pane back from B -> A, removing it from
        // A.retired and bumping A.revision.
        let view_a_after = View {
            revision: 2,
            panes: vec![pane.clone()],
            retired: vec![],
            ..View::empty(Scope::Channel(channel_a))
        };
        let view_b_after = View {
            revision: 2,
            panes: vec![],
            retired: vec![pane.id],
            ..View::empty(Scope::Channel(channel_b))
        };
        if split_reads {
            let identity = model.identity;
            let transfer_edit = ModelEdit::ChangeView {
                scope: Scope::Channel(channel_b),
                expected_revision: 1,
                operation: uuid::Uuid::new_v4(),
                change: Change::Transfer {
                    id: pane.id,
                    destination: Scope::Channel(channel_a),
                    before: None,
                },
            };
            model.sequence += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: model.sequence,
                edit: transfer_edit.clone(),
                changes: EdgeChanges {
                    identity: Some(identity),
                    views: ViewChanges {
                        sequence: model.sequence,
                        views: vec![view_b_after],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }));
            assert!(!app.shared_views.closed.contains(&pane.id));
            model.sequence += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Changed {
                sequence: model.sequence,
                edit: transfer_edit,
                changes: EdgeChanges {
                    identity: Some(identity),
                    views: ViewChanges {
                        sequence: model.sequence,
                        views: vec![view_a_after],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            }));
        } else {
            model.sequence += 1;
            model.views = vec![view_a_after, view_b_after];
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
        }

        let card = app
            .card_state(pane.id)
            .expect("explicitly closed card stays recorded");
        assert!(
            !card.existence.is_open(),
            "split_reads={split_reads}: B -> A transfer must not resurrect a locally closed chat"
        );
        assert!(!cagents_window_store::card_may_return_as_chat(card));
        assert!(!app.shared_views.chat_returns.contains(&pane.id));
        assert!(!app.workspace.order().any(|id| id == pane.id));
        assert!(!app.cards.contains_key(&pane.id));
    }
}

#[test]
fn a_closed_non_chat_or_archived_terminal_card_is_not_dropped_or_reopened_by_a_view() {
    use crate::model::{BrowserId, BrowserRestoreFidelity, BrowserSession};
    use crate::workspace_model::views::{Scope, View};

    for archived_terminal in [false, true] {
        let (mut app, _, mut pane, channel) = unloaded_chat_label_fixture();
        let CardKind::Chat(mut chat) = pane.kind.clone() else {
            unreachable!("the fixture represents a chat");
        };
        chat.proof = Some(crate::model::HostSessionProof {
            host_session_id: "non-chat-host".into(),
            boot_id: "non-chat-boot".into(),
            host_incarnation: "non-chat-incarnation".into(),
        });
        chat.launch.session_id = Some("non-chat-thread".into());
        let closed_kind = if archived_terminal {
            let CardKind::Terminal(mut terminal) = super::super::tests::terminal_card_state().kind
            else {
                unreachable!("the fixture represents a terminal");
            };
            terminal.continuity = TerminalContinuity::Failed {
                typed_error: crate::model::RuntimeError {
                    code: "archived_transcript".into(),
                    message: "Archived transcript has no process to resume".into(),
                },
                retryable: false,
            };
            CardKind::Terminal(terminal)
        } else {
            CardKind::Browser(BrowserSession {
                id: BrowserId::new(),
                current_url: "https://example.com".parse().unwrap(),
                history: vec![],
                history_index: 0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                fidelity: BrowserRestoreFidelity::UrlOnly,
            })
        };
        Arc::make_mut(&mut app.durable).cards.push(CardState {
            id: pane.id,
            generation: 1,
            title: "Closed".into(),
            width_fraction: 0.5,
            existence: Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("closed by user".into()),
                },
            },
            kind: closed_kind.clone(),
        });
        app.workspace = Workspace::default();
        app.workspace.resize_viewport(1100.0);
        Arc::make_mut(&mut app.durable).active_channel = Some(channel);

        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents.clear();
        model.views = vec![View {
            revision: 1,
            panes: vec![],
            retired: vec![pane.id],
            ..View::empty(Scope::Channel(channel))
        }];
        drop(app.apply_workspace_model_update(connected(model.clone())));
        assert!(app.shared_views.closed.contains(&pane.id));

        pane.kind = CardKind::Chat(chat);
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].retired.clear();
        model.views[0].panes = vec![pane.clone()];
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));

        assert!(
            app.shared_views.closed.contains(&pane.id),
            "archived_terminal={archived_terminal}: closed set keeps non-returnable card"
        );
        let card = app
            .card_state(pane.id)
            .expect("closed card must stay in durable.cards");
        assert!(!card.existence.is_open());
        assert!(!cagents_window_store::card_may_return_as_chat(card));
        assert_eq!(card.kind, closed_kind);
        assert!(!app.shared_views.chat_returns.contains(&pane.id));
        assert!(!app.workspace.order().any(|id| id == pane.id));
    }
}

#[test]
fn delayed_automation_pane_open_leaves_the_keyboard_in_sidebar_search() {
    let (mut app, mut model, pane, _) = mounted_automation_chat();
    let mut frames = super::super::tests::AppFrames::new();
    drop(app.update(Message::FocusCard(pane.id)));
    let mut opened = app
        .shared_views
        .automation_interaction
        .reply(pane.id, model.identity)
        .expect("choosing the automatic pane starts its durable claim");

    let focus_search = app.update(Message::FocusProjectSearch);
    frames.settle(&mut app, focus_search);
    assert_eq!(frames.focused, Some(sidebar::search_focus_id()));

    model.sequence += 1;
    model.agents[0].origin = crate::agent_execution::Origin::User;
    opened.result = Arc::new(Ok(Some(model)));
    let reply = app.update(Message::AutomationPaneOpened(opened));
    frames.settle(&mut app, reply);

    assert_eq!(app.workspace.focused(), Some(pane.id));
    assert_eq!(frames.focused, Some(sidebar::search_focus_id()));
    assert!(!app.shared_views.automation_interaction.protects(pane.id));
}

#[test]
fn reordering_claims_the_dragged_run_and_never_its_neighbor() {
    use crate::agent_execution::Origin;
    use crate::workspace_model::views::Change;

    for drag_run in [true, false] {
        let (mut app, mut model, run, _) = mounted_automation_chat();
        app.active_workspace = Some("/repo".into());
        let mut ordinary = run.clone();
        ordinary.id = CardId::new();
        ordinary.title = "Ordinary chat".into();
        let CardKind::Chat(session) = &mut ordinary.kind else {
            unreachable!("the run pane is a chat");
        };
        session.id = crate::model::TerminalId::new();
        session.launch.session_id = Some("ordinary-chat".into());

        let (first, second) = if drag_run {
            (run.clone(), ordinary)
        } else {
            (ordinary, run.clone())
        };
        let (dragged, other) = (first.id, second.id);
        model.sequence += 1;
        model.projects.push(ModelProject {
            repository: model.agents[0].spec.target.repository.clone(),
            name: "repo".into(),
            kind: ProjectKind::Git,
            ordinal: 0,
        });
        model.views[0].revision += 1;
        model.views[0].panes = vec![first, second];
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [dragged, other]);
        let published = intercept_publishes(&mut app);

        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event: WorkspaceViewportEvent::Reordered {
                card: dragged,
                before: None,
            },
        }));
        let reply = app
            .shared_views
            .automation_interaction
            .reply(run.id, model.identity);
        assert_eq!(reply.is_some(), drag_run);
        if let Some(mut opened) = reply {
            assert_eq!(app.workspace.order().collect::<Vec<_>>(), [dragged, other]);
            assert!(drain(&published).iter().all(|edit| !matches!(
                edit,
                ModelEdit::ChangeView {
                    change: Change::Move { .. },
                    ..
                }
            )));
            model.sequence += 1;
            model.agents[0].origin = Origin::User;
            opened.result = Arc::new(Ok(Some(model)));
            drop(app.update(Message::AutomationPaneOpened(opened)));
        }

        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [other, dragged]);
        assert_eq!(
            app.workspace_model.agents[0].origin == Origin::User,
            drag_run
        );
        assert!(drain(&published).iter().any(|edit| matches!(
            edit,
            ModelEdit::ChangeView {
                change: Change::Move { id, before: Some(before) },
                ..
            } if *id == other && *before == dragged
        )));
    }
}

#[test]
fn dropping_an_automatic_pane_waits_for_republication_before_moving() {
    use crate::workspace_model::views::{Change, Scope, View};

    let (mut app, mut model, pane, source) = mounted_automation_chat();
    let destination = ChannelId::new();
    let repository = model.agents[0].spec.target.repository.clone();
    let mut channel = shared(destination, &repository, "Destination", 2);
    channel.title_source = crate::model::ChannelTitleSource::Manual;
    model.sequence += 1;
    model.projects.push(ModelProject {
        repository,
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    });
    model.channels.push(channel);
    model.views.push(View::empty(destination));
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    assert!(app.shared_views.scope_settled(&Scope::Channel(destination)));
    assert!(app.can_move_pane_to_channel(pane.id, destination));
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::PaneDropToChannel {
        generation: app.workspace_view_generation,
        card: pane.id,
        channel: destination,
    }));
    let mut opened = app
        .shared_views
        .automation_interaction
        .reply(pane.id, model.identity)
        .expect("the drop claims the pane before transferring it");

    let mut withdrawn = model.clone();
    withdrawn.sequence += 1;
    withdrawn.views[0].revision += 1;
    withdrawn.views[0].panes.clear();
    withdrawn.agents.clear();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(withdrawn)));
    assert!(app.workspace.card(pane.id).is_some());
    assert!(!app.pane_transfer_pending(pane.id));

    model.sequence += 2;
    model.views[0].revision += 2;
    let expected_revision = model.views[0].revision;
    model.agents[0].origin = crate::agent_execution::Origin::User;
    opened.result = Arc::new(Ok(Some(model)));
    drop(app.update(Message::AutomationPaneOpened(opened)));

    assert!(app.pane_transfer_pending(pane.id));
    assert!(drain(&published).iter().any(|edit| matches!(
        edit,
        ModelEdit::ChangeView {
            scope: Scope::Channel(from),
            expected_revision: revision,
            change: Change::Transfer {
                id,
                destination: Scope::Channel(to),
                ..
            },
            ..
        } if *from == source && *to == destination && *id == pane.id && *revision == expected_revision
    )));
}

#[test]
fn focus_and_first_chat_edit_claim_an_automatic_pane_before_withdrawal() {
    for (focus, transport_lost) in [(false, false), (true, false), (false, true)] {
        let (mut app, mut model, pane, _) = mounted_automation_chat();
        if focus {
            drop(app.update(Message::FocusCard(pane.id)));
            assert!(
                app.shared_views.automation_interaction.protects(pane.id),
                "explicit focus claims the pane before the window can use it"
            );
        }
        let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
            panic!("expected the automation chat to attach");
        };
        let draft = "Keep this unsent follow-up";
        let action = super::super::chat_ui::Action::Composer(
            runtime.target,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(
                Arc::new(draft.into()),
            )),
        );
        drop(app.handle_chat_ui(action));
        assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(""));
        let mut withdrawn = model.clone();
        withdrawn.sequence += 1;
        withdrawn.views[0].revision += 1;
        withdrawn.views[0].panes.clear();
        drop(app.apply_workspace_model_update(ModelUpdate::Read(withdrawn)));
        assert!(app.workspace.card(pane.id).is_some());
        assert!(app.cards.contains_key(&pane.id));

        // The registry has committed Open. A view read captured before it
        // must not discard this pane or turn its draft into a closed draft.
        let mut opened = app
            .shared_views
            .automation_interaction
            .reply(pane.id, model.identity)
            .expect("interaction must request durable Open");
        opened.result = Arc::new(if transport_lost {
            Err("The connection closed during Open".into())
        } else {
            model.sequence += 2;
            model.views[0].revision += 2;
            Ok(Some(model))
        });
        drop(app.update(Message::AutomationPaneOpened(opened)));
        assert_eq!(
            app.chat_start_intent_for_test(pane.id),
            (!transport_lost).then_some(crate::chat::Intent::RestoreExisting),
            "a republished chat refreshes its exact attachment without a provider launch"
        );
        assert_eq!(app.workspace.focused(), Some(pane.id));
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), [pane.id]);
        assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(draft));
        let saved = app.persistent_workspace();
        assert_eq!(saved.chat_drafts[&pane.id], draft);
        assert!(!saved.kept_chat_drafts.contains_key(&pane.id));
    }
}

/// Answers a request about the pane of a background run that waits: its
/// automation keeps the conversation.
fn keep_background_run(app: &mut Cagents, card: CardId) {
    let mut opened = app
        .shared_views
        .automation_interaction
        .reply(card, app.workspace_model.identity)
        .expect("reading the pane asks who keeps its conversation");
    opened.kept = true;
    drop(app.update(Message::AutomationPaneOpened(opened)));
}

fn automation_chat_target(app: &Cagents, card: CardId) -> super::super::chat_ui::Target {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("expected the automation chat to attach");
    };
    runtime.target
}

/// An automation's chat that nobody has opened takes the place of a pane being
/// typed in. What was meant for that one neither opens the run nor joins its
/// draft.
#[test]
fn typing_for_a_lost_pane_does_not_open_a_run_in_its_place() {
    use super::super::tests::KeyPress;

    let (mut app, _, pane, _) = mounted_automation_chat();
    drop(app.workspace.focus(pane.id).unwrap());
    assert!(app.automation_pane_needs_open(pane.id));
    let draft = app.chat_composer_text(pane.id);
    drop(app.unasked_after(Some(CardId::new()), |app| app.focus_pane_keyboard(pane.id)));
    assert!(app.landed_on(pane.id));
    drop(app.update(Message::KeyEvent {
        event: KeyPress::character("x").typing_event(),
        captured: false,
    }));
    assert_eq!(app.chat_composer_text(pane.id), draft);
    assert!(app.automation_pane_needs_open(pane.id));
    assert!(!app.shared_views.automation_interaction.protects(pane.id));
    assert!(app.landed_on(pane.id), "the letter goes on with the typing");
}

#[test]
fn a_background_run_stays_while_it_is_read_and_goes_once_left() {
    for closed_agent in [false, true] {
        let (mut app, mut model, pane, _) = mounted_automation_chat();
        let elsewhere = model.agents[0].spec.target.channel().unwrap();
        drop(app.update(Message::FocusCard(pane.id)));
        keep_background_run(&mut app, pane.id);
        assert!(
            !app.shared_views.automation_interaction.protects(pane.id),
            "reading the run does not make it the person's"
        );
        assert!(!app.automation_pane_needs_open(pane.id));

        // The run ends: a fresh one's agent leaves the list with its pane, a
        // reused one's stays for the next run.
        let published = intercept_publishes(&mut app);
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes.clear();
        if closed_agent {
            model.agents.clear();
        }
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
        drop(app.reconcile_shared_views());
        assert!(app.workspace.card(pane.id).is_some());
        assert!(app.cards.contains_key(&pane.id));
        assert!(
            drain(&published).iter().all(|edit| !matches!(
                edit,
                ModelEdit::ChangeView { change, .. } if change.pane_id() == pane.id
            )),
            "a pane held only for its reader is not shared again"
        );

        drop(app.navigate_to_channel(elsewhere));
        assert!(app.workspace.card(pane.id).is_none());
        drop(app.update(Message::AutomationPaneLeft));
        assert!(app.card_state(pane.id).is_none());
        assert!(!app.cards.contains_key(&pane.id));
    }
}

#[test]
fn a_background_run_in_view_stays_without_being_focused() {
    for kept in [false, true] {
        let (mut app, mut model, pane, _) = mounted_automation_chat();
        assert_eq!(
            app.workspace.visibility(pane.id),
            Some(VisibilityClass::Visible)
        );
        let seen = app
            .shared_views
            .automation_interaction
            .seen_reply(pane.id, model.identity, Some(kept))
            .expect("bringing the pane into view asks whether its automation keeps it");
        assert_eq!(
            app.look_at_automation_pane(pane.id).units(),
            0,
            "an in-flight check is not duplicated"
        );
        drop(app.update(seen));
        assert!(!app.shared_views.automation_interaction.protects(pane.id));

        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes.clear();
        let elsewhere = model.agents[0].spec.target.channel().unwrap();
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
        assert_eq!(app.card_state(pane.id).is_some(), kept);

        drop(app.navigate_to_channel(elsewhere));
        drop(app.update(Message::AutomationPaneLeft));
        assert!(app.card_state(pane.id).is_none());
    }
}

#[test]
fn a_restored_background_run_pane_stays_when_its_run_ends_until_left() {
    for focused in [false, true] {
        let (mut app, mut model, mut pane, destination) = mounted_automation_chat();
        let elsewhere = model.agents[0].spec.target.channel().unwrap();
        pane.width_fraction = 0.4;
        let mut sibling = pane.clone();
        sibling.id = CardId::new();
        sibling.title = "Ordinary chat".into();
        let CardKind::Chat(session) = &mut sibling.kind else {
            unreachable!("the run pane is a chat");
        };
        session.id = crate::model::TerminalId::new();
        session.launch.session_id = Some("ordinary-chat".into());

        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes = vec![sibling.clone(), pane.clone()];
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        let saved_focus = if focused { pane.id } else { sibling.id };
        drop(app.workspace.focus(saved_focus).unwrap());
        let durable = Arc::make_mut(&mut app.durable);
        durable.focused = Some(saved_focus);
        if let Some(channel) = durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == destination)
        {
            channel.focused = Some(saved_focus);
        }
        let restored_state = app.persistent_workspace();

        let mut restored = super::super::tests::context_inspector_test_app(false);
        restored.durable = restored_state;
        restored.sidebar_model = app.sidebar_model.clone();
        restored.workspace = Cagents::rebuild_workspace(&restored.durable);
        restored.workspace.resize_viewport(1100.0);
        restored.chat_ui = super::super::chat_ui::State::for_workspace(&restored.durable);
        restored.shared_views = super::super::shared_views::State::for_workspace(&restored.durable);
        drop(restored.restore_worktree_scope());
        drop(restored.initialize_runtimes());
        assert_eq!(restored.workspace.focused(), Some(saved_focus));
        assert_eq!(
            restored.workspace.visibility(pane.id),
            Some(VisibilityClass::Visible)
        );
        assert!(
            restored
                .shared_views
                .automation_interaction
                .seen_reply(pane.id, model.identity, Some(true))
                .is_none(),
            "before the registry connects, the restored pane has not been asked about"
        );

        let connected_task = restored.apply_workspace_model_update(connected(model.clone()));
        assert_ne!(connected_task.units(), 0);
        let seen = restored
            .shared_views
            .automation_interaction
            .seen_reply(pane.id, model.identity, Some(true))
            .expect("connecting a restored window asks about its visible automation pane");
        drop(restored.update(seen));
        assert!(
            !restored
                .shared_views
                .automation_interaction
                .protects(pane.id),
            "restoring and viewing the run does not claim it"
        );

        // The run ends while the restored pane is still in view, never clicked.
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0]
            .panes
            .retain(|candidate| candidate.id != pane.id);
        drop(restored.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        assert!(restored.card_state(pane.id).is_some());
        assert!(restored.workspace.card(pane.id).is_some());

        // Leaving the pane releases it once its run has ended.
        drop(restored.navigate_to_channel(elsewhere));
        assert!(restored.workspace.card(pane.id).is_none());
        drop(restored.update(Message::AutomationPaneLeft));
        assert!(restored.card_state(pane.id).is_none());
        assert!(!restored.cards.contains_key(&pane.id));
    }
}

#[test]
fn an_ordinary_automation_chat_is_not_reasked_when_scrolled_back_into_view() {
    let (mut app, mut model, pane, destination) = mounted_automation_chat();
    let elsewhere = model.agents[0].spec.target.channel().unwrap();
    let agent = model.agents[0].clone();
    assert_eq!(
        app.workspace.visibility(pane.id),
        Some(VisibilityClass::Visible)
    );

    // A failed check does not cache "not kept": coming back into view retries.
    let failed = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, None)
        .expect("first view asks whether the automation keeps it");
    drop(app.update(failed));
    drop(app.navigate_to_channel(elsewhere));
    drop(app.navigate_to_channel(destination));
    let seen = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(false))
        .expect("a failed check is retried when the pane comes back into view");
    drop(app.update(seen));
    assert!(!app.shared_views.automation_interaction.protects(pane.id));
    assert!(app.automation_pane_needs_open(pane.id));

    // Once the daemon says the automation does not keep it, leaving and
    // returning does not ask again.
    for _ in 0..2 {
        drop(app.navigate_to_channel(elsewhere));
        assert!(app.workspace.visibility(pane.id).is_none());
        drop(app.navigate_to_channel(destination));
        assert_eq!(
            app.workspace.visibility(pane.id),
            Some(VisibilityClass::Visible)
        );
        assert!(
            app.shared_views
                .automation_interaction
                .seen_reply(pane.id, model.identity, Some(false))
                .is_none(),
            "an ordinary automation chat is not re-asked when scrolled back into view"
        );
        assert_eq!(app.look_at_automation_pane(pane.id).units(), 0);
    }

    // An execution edge for a reused conversation re-checks it in view, so a
    // later background run in the same conversation is still held.
    model.sequence += 1;
    let rechecked = app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: model.sequence,
        edit: ModelEdit::AgentsChanged,
        changes: EdgeChanges {
            identity: Some(model.identity),
            effects: EditEffects {
                agents: vec![agent],
                ..Default::default()
            },
            ..Default::default()
        },
    });
    assert_ne!(rechecked.units(), 0);
    let kept = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(true))
        .expect("a new execution edge re-checks a reused automation pane in view");
    drop(app.update(kept));

    model.sequence += 1;
    model.views[0].revision += 1;
    model.views[0].panes.clear();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
    assert!(app.card_state(pane.id).is_some());

    drop(app.navigate_to_channel(elsewhere));
    drop(app.update(Message::AutomationPaneLeft));
    assert!(app.card_state(pane.id).is_none());
}

#[test]
fn a_remembered_ordinary_automation_chat_still_claims_on_focus_and_rechecks_after_reopen() {
    let (mut app, mut model, pane, _) = mounted_automation_chat();
    let seen = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(false))
        .expect("first view asks whether the automation keeps it");
    drop(app.update(seen));
    assert_eq!(app.look_at_automation_pane(pane.id).units(), 0);

    // Withdrawing and reopening a reused conversation clears the cached answer.
    model.sequence += 1;
    model.views[0].revision += 1;
    model.views[0].panes.clear();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    assert!(app.card_state(pane.id).is_none());

    model.sequence += 1;
    model.views[0].revision += 1;
    model.views[0].panes.push(pane.clone());
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    let reseen = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(false))
        .expect("a reopened automation pane asks again");
    drop(app.update(reseen));
    assert_eq!(app.look_at_automation_pane(pane.id).units(), 0);

    // Focusing an ordinary automation chat still claims it via Open.
    drop(app.update(Message::FocusCard(pane.id)));
    let opened = app
        .shared_views
        .automation_interaction
        .reply(pane.id, model.identity)
        .expect("focusing a remembered ordinary automation chat still claims it");
    drop(app.update(Message::AutomationPaneOpened(opened)));
    assert!(app.shared_views.automation_interaction.protects(pane.id));
}

#[test]
fn a_failed_visibility_check_does_not_retry_on_unrelated_reconcile() {
    let (mut app, model, pane, _) = mounted_automation_chat();
    let failed = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, None)
        .expect("first view asks whether the automation keeps it");
    drop(app.update(failed));

    // An unrelated reconciliation or unchanged edge must not start a retry
    // loop or trip the reconcile oracle when skipped.
    assert_eq!(app.reconcile_shared_views().units(), 0);
    drop(app.reconcile_workspace_model());
    assert!(
        app.shared_views
            .automation_interaction
            .seen_reply(pane.id, model.identity, Some(true))
            .is_none()
    );

    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence: model.sequence,
        edit: ModelEdit::AgentsChanged,
        changes: EdgeChanges {
            identity: Some(model.identity),
            ..Default::default()
        },
    }));
    assert!(
        app.shared_views
            .automation_interaction
            .seen_reply(pane.id, model.identity, Some(true))
            .is_none()
    );
}

#[test]
fn same_registry_reconnect_and_newer_read_recheck_remembered_ordinary_panes() {
    let (mut app, mut model, pane, _) = mounted_automation_chat();
    let seen = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(false))
        .expect("first view asks whether the automation keeps it");
    drop(app.update(seen));
    assert_eq!(app.look_at_automation_pane(pane.id).units(), 0);

    // A same-registry reconnect drops cached "not kept" answers and re-checks
    // visible automation panes.
    let reconnected = app.apply_workspace_model_update(connected(model.clone()));
    assert_ne!(reconnected.units(), 0);
    let after_reconnect = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(false))
        .expect("a same-registry reconnect re-checks visible automation panes");
    drop(app.update(after_reconnect));
    assert_eq!(app.look_at_automation_pane(pane.id).units(), 0);

    // A Read snapshot that advances past the last seen sequence (and can
    // overtake an AgentsChanged edge) also clears "not kept" and re-checks.
    model.sequence += 1;
    let read = app.apply_workspace_model_update(ModelUpdate::Read(model.clone()));
    assert_ne!(read.units(), 0);
    let after_read = app
        .shared_views
        .automation_interaction
        .seen_reply(pane.id, model.identity, Some(true))
        .expect("a newer Read snapshot re-checks visible automation panes");
    drop(app.update(after_read));

    // Active reading holds survive both a newer Read and a reconnect.
    model.sequence += 1;
    model.views[0].revision += 1;
    model.views[0].panes.clear();
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    assert!(app.card_state(pane.id).is_some());
    drop(app.apply_workspace_model_update(connected(model)));
    assert!(app.card_state(pane.id).is_some());
}

/// The next run of a reused conversation can wait while the person still has
/// the last one's pane in view.
#[test]
fn a_run_that_waits_while_the_last_ones_pane_is_held_goes_on_in_it() {
    let (mut app, mut model, pane, _) = mounted_automation_chat();
    let elsewhere = model.agents[0].spec.target.channel().unwrap();
    drop(app.update(Message::FocusCard(pane.id)));
    keep_background_run(&mut app, pane.id);
    let published = intercept_publishes(&mut app);
    let mut list = |app: &mut Cagents, listed: bool| {
        model.sequence += 1;
        model.views[0].revision += 1;
        model.views[0].panes = if listed {
            vec![pane.clone()]
        } else {
            Vec::new()
        };
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
        let panes = app.workspace.order().filter(|id| *id == pane.id).count();
        assert_eq!(panes, 1);
        assert!(app.cards.contains_key(&pane.id));
        assert!(!app.shared_views.automation_interaction.protects(pane.id));
    };

    list(&mut app, false);
    list(&mut app, true);
    assert!(app.shared_views.attached.contains(&pane.id));
    // It ends too, still in view.
    list(&mut app, false);
    assert!(drain(&published).iter().all(|edit| !matches!(
        edit,
        ModelEdit::ChangeView { change, .. } if change.pane_id() == pane.id
    )));

    drop(app.navigate_to_channel(elsewhere));
    drop(app.update(Message::AutomationPaneLeft));
    assert!(app.card_state(pane.id).is_none());
}

#[test]
fn answering_a_background_run_leaves_it_and_typing_claims_it() {
    use super::super::chat_ui::Action;

    let (mut app, model, pane, _) = mounted_automation_chat();
    drop(app.update(Message::FocusCard(pane.id)));
    // What is done before the daemon says who keeps the conversation counts
    // the same.
    let target = automation_chat_target(&app, pane.id);
    drop(app.handle_chat_ui(Action::CloseDenialNote(target, "request".into())));
    keep_background_run(&mut app, pane.id);
    let claim = |app: &Cagents| {
        app.shared_views
            .automation_interaction
            .reply(pane.id, model.identity)
    };
    assert!(claim(&app).is_none());
    drop(app.handle_chat_ui(Action::CloseDenialNote(target, "request".into())));
    assert!(claim(&app).is_none(), "an answer claims nothing");
    for command in [
        crate::chat::Command::Seek { index: 0 },
        crate::chat::Command::LoadLater,
        crate::chat::Command::LoadEarlier,
    ] {
        let read = format!("{command:?}");
        drop(app.handle_chat_ui(Action::Command(target, command)));
        assert!(claim(&app).is_none(), "{read} claims nothing");
    }

    let draft = "Something else";
    drop(app.handle_chat_ui(Action::Composer(
        target,
        iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Paste(Arc::new(
            draft.into(),
        ))),
    )));
    let opened = claim(&app).expect("a message of their own claims the conversation");
    drop(app.update(Message::AutomationPaneOpened(opened)));
    assert!(app.shared_views.automation_interaction.protects(pane.id));
    assert_eq!(app.chat_composer_text(pane.id).as_deref(), Some(draft));
}

/// Closing the tab of a run that waits is not ending its chat: the row stays.
#[test]
fn closing_a_waiting_background_runs_tab_keeps_its_row() {
    let (mut app, _, pane, destination) = mounted_automation_chat();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&pane.id) else {
        panic!("expected the automation chat to attach");
    };
    let handle = runtime.handle().unwrap().clone();
    let mut snapshot = (*handle.snapshot()).clone();
    snapshot.busy = true;
    handle.publish_snapshot_for_test(snapshot);
    let published = intercept_publishes(&mut app);

    drop(app.update(Message::CloseCard(pane.id)));

    assert!(app.workspace.shown().all(|shown| shown != pane.id));
    assert!(
        app.card_state(pane.id)
            .is_some_and(|card| card.existence.is_open())
    );
    assert!(
        app.durable
            .channels
            .iter()
            .any(|channel| { channel.id == destination && channel.cards.contains(&pane.id) })
    );
    assert!(drain(&published).iter().all(|edit| !matches!(
        edit,
        ModelEdit::ChangeView { change, .. } if change.pane_id() == pane.id
    )));
}

#[test]
fn a_retired_channel_can_rehome_its_reusable_automation_pane() {
    use crate::workspace_model::views::{Scope, View};

    for edge in [false, true] {
        let (mut app, mut agent, pane, destination) = unloaded_chat_label_fixture();
        agent.origin = crate::agent_execution::Origin::Automation {
            id: uuid::Uuid::new_v4(),
        };
        let replacement = agent.spec.target.channel().unwrap();
        app.chrome_ui
            .agent_labels
            .insert(agent.id, pane.title.clone());
        let mut model = std::mem::take(&mut app.workspace_model).into_model();
        model.agents = vec![agent.clone()];
        let deleted = Scope::Channel(destination);
        let deleted_scope = deleted.clone();
        model.views.push(View {
            revision: 1,
            panes: vec![pane.clone()],
            ..View::empty(deleted.clone())
        });
        drop(app.apply_workspace_model_update(connected(model.clone())));
        assert!(app.cards.contains_key(&pane.id));

        model.sequence += 1;
        model.channels.retain(|channel| channel.id != destination);
        model.views.clear();
        let removed = if edge {
            observed(
                &app.workspace_model,
                model.sequence,
                ModelEdit::DeleteChannel { id: destination },
                EditEffects {
                    removed_channels: vec![destination],
                    views: vec![crate::workspace_model::delta::ViewRevision {
                        scope: deleted,
                        before: Some(1),
                        after: None,
                    }],
                    ..Default::default()
                },
            )
        } else {
            ModelUpdate::Read(model.clone())
        };
        assert!(app.shared_views.holds_as_shared(&deleted_scope, pane.id));
        drop(app.apply_workspace_model_update(removed));
        assert!(app.card_state(pane.id).is_none());
        assert!(!app.cards.contains_key(&pane.id));
        assert!(!app.shared_views.closed.contains(&pane.id));
        assert!(!app.shared_views.holds_as_shared(&deleted_scope, pane.id));

        let published = intercept_publishes(&mut app);
        model.sequence += 1;
        agent.placement = Scope::Channel(replacement);
        model.agents = vec![agent];
        model.views.push(View {
            revision: 2,
            panes: vec![pane.clone()],
            ..View::empty(Scope::Channel(replacement))
        });
        drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
        assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
        assert!(app.cards.contains_key(&pane.id));
        let owner = app
            .durable
            .channels
            .iter()
            .find(|row| row.id == replacement)
            .unwrap();
        assert_eq!(owner.cards, [pane.id]);
        // The registry moved it: the window has no move of its own to publish.
        drop(app.reconcile_workspace_model());
        assert!(drain(&published).iter().all(|edit| !matches!(
            edit,
            ModelEdit::ChangeView { change, .. } if change.pane_id() == pane.id
        )));
    }
}

#[test]
#[ignore = "measures workspace sync with 480 existing automation panes"]
fn workspace_sync_with_retained_automation_panes() {
    use crate::agent_execution::{HostedSession, Origin, Placement};
    use crate::workspace_model::views::{Scope, View};

    let (mut app, template, template_pane, _) = unloaded_chat_label_fixture();
    let project = app.sidebar_model.projects[0].id;
    let repository = template.spec.target.repository.clone();
    let automation = uuid::Uuid::new_v4();
    let mut model = registry(Vec::new());
    for ordinal in 0..24 {
        let channel = ChannelId::new();
        let title = format!("Workspace channel {ordinal}");
        model
            .channels
            .push(shared(channel, &repository, &title, ordinal));
        Arc::make_mut(&mut app.durable)
            .channels
            .push(local(channel, project, &title, ordinal));
        let mut view = View::empty(Scope::Channel(channel));
        view.revision = 1;
        for _ in 0..20 {
            let mut agent = template.clone();
            let mut pane = template_pane.clone();
            let CardKind::Chat(session) = &mut pane.kind else {
                unreachable!()
            };
            session.id = TerminalId::new();
            agent.id = crate::model::AgentId::new();
            agent.origin = Origin::Automation { id: automation };
            agent.placement = Placement::Channel(channel);
            agent.spec.target.placement = Some(agent.placement.clone());
            agent.session = Some(HostedSession::Chat(session.clone()));
            pane.id = CardId::from_uuid(agent.id.as_uuid());
            app.chrome_ui
                .agent_labels
                .insert(agent.id, pane.title.clone());
            model.agents.push(agent);
            view.panes.push(pane);
        }
        model.views.push(view);
    }
    let started = Instant::now();
    drop(app.apply_workspace_model_update(connected(model)));
    let initial = started.elapsed();
    assert_eq!(
        app.workspace_model
            .agents
            .iter()
            .filter(|agent| app
                .cards
                .contains_key(&CardId::from_uuid(agent.id.as_uuid())))
            .count(),
        480
    );
    let mut samples = (0..21)
        .map(|_| {
            let started = Instant::now();
            drop(app.reconcile_workspace_model());
            started.elapsed()
        })
        .collect::<Vec<_>>();
    samples.sort_unstable();
    println!(
        "480 retained panes in 24 channels: initial {:.3?}, mounted median {:.3?}, p90 {:.3?}",
        initial, samples[10], samples[18]
    );
}

/// A managed pane whose saved proof no longer matches its registry actor
/// is fenced by itself. Its scope still seeds and projects its other
/// panes, while the fenced pane keeps this window's card, presentation and
/// place and is never seeded, rewritten, moved or closed from here. With
/// `elsewhere`, the view placing it belongs to another channel while this
/// window still shows it here.
#[test]
fn stale_managed_pane_is_fenced_alone_while_its_scope_seeds_and_projects() {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    use crate::workspace_model::views::{Change, Pane, Scope, View};
    for ((closed, elsewhere), close_it) in [(false, false), (true, false), (false, true)]
        .into_iter()
        .flat_map(|variant| [(variant, false), (variant, true)])
    {
        let (mut app, project, repository) = app_with_project();
        let channel = ChannelId::new();
        let other = ChannelId::new();
        let scope = Scope::Channel(channel);
        let owner = Scope::Channel(if elsewhere { other } else { channel });
        let sibling = app.durable.cards[0].id;
        let CardKind::Terminal(mut registered) = super::super::tests::terminal_card_state().kind
        else {
            unreachable!()
        };
        registered.launch.working_directory = "/repo".into();
        let live = |boot: &str, incarnation: &str| TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("managed-host"),
            boot_id: crate::model::BootId::new(boot),
            host_incarnation: crate::model::HostIncarnation::new(incarnation),
        };
        registered.continuity = live("previous-boot", "managed-incarnation");
        let mut current = registered.clone();
        current.continuity = live("current-boot", "managed-incarnation");
        let mut partial = registered.clone();
        partial.continuity = live("current-boot", "another-incarnation");
        let mut agent = Agent {
            id: crate::model::AgentId::new(),
            name: None,
            origin: Origin::User,
            spec: Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                target: Target {
                    repository: repository.clone(),
                    directory: "/repo".into(),
                    placement: Some(Placement::Channel(channel)),
                },
                surface: Surface::Terminal,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            placement: Placement::Channel(channel),
            session: Some(HostedSession::Terminal(registered.clone())),
            console: Some(registered.clone()),
            created_ms: 0,
            closed,
        };
        let managed = CardId::from_uuid(agent.id.as_uuid());
        let mut kept = super::super::tests::terminal_card_state();
        kept.id = managed;
        kept.title = "Kept local title".into();
        kept.width_fraction = 0.4;
        kept.kind = CardKind::Terminal(registered.clone());
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(kept.clone());
        let mut local_channel = local(channel, project, "Channel", 0);
        local_channel.cards = vec![sibling, managed];
        local_channel.focused = Some(sibling);
        durable.channels.push(local_channel);
        durable.channels.push(local(other, project, "Other", 1));
        durable.active_channel = Some(channel);
        app.chrome_ui
            .user_titles
            .insert(managed, "Kept user title".into());
        let canonical = Pane {
            id: managed,
            title: "Canonical title".into(),
            user_title: Some("Canonical user title".into()),
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.8,
            kind: CardKind::Terminal(current.clone()),
            scope: Some("/repo".into()),
        };
        let mut model = registry(vec![
            shared(channel, &repository, "Channel", 0),
            shared(other, &repository, "Other", 1),
        ]);
        model.views.push(View {
            scope: owner.clone(),
            revision: 3,
            panes: vec![canonical.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        });
        model.agents.push(agent.clone());
        let published = intercept_publishes(&mut app);
        drop(app.apply_workspace_model_update(connected(model.clone())));
        assert!(app.shared_views.quarantined.contains(&managed));
        assert!(app.shared_views.blocked.is_empty());
        let requests: Vec<_> = std::iter::from_fn(|| published.try_recv_request().ok()).collect();
        let edits: Vec<_> = requests
            .iter()
            .map(|request| request.edit.clone())
            .collect();
        let seeds = edits
            .iter()
            .filter_map(|edit| match edit {
                ModelEdit::SeedView {
                    scope: seeded,
                    panes,
                    closed,
                } if *seeded == scope => Some((panes, closed)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(seeds.len(), 1, "the scope seeds despite its stale pane");
        assert!(seeds[0].0.iter().any(|pane| pane.id == sibling));
        assert!(!seeds[0].0.iter().any(|pane| pane.id == managed));
        assert!(!seeds[0].1.contains(&managed));
        assert!(!edits.iter().any(|edit| matches!(edit,
            ModelEdit::ChangeView { change, .. } if change_mentions(change, managed))));

        // The host appends the seeded sibling after the saved pane.
        let sibling_pane = Pane::from_card(app.card_state(sibling).unwrap(), None).unwrap();
        if elsewhere {
            model.views.push(View {
                scope: scope.clone(),
                revision: 1,
                panes: vec![sibling_pane],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            });
        } else {
            model.views[0].panes.push(sibling_pane);
            model.views[0].revision += 1;
        }
        for request in requests {
            let ModelEdit::SeedView { scope: seeded, .. } = &request.edit else {
                continue;
            };
            if seeded != &scope && seeded != &Scope::Channel(other) {
                continue;
            }
            // An empty seed creates a view if this scope had no stored row.
            if !model.views.iter().any(|view| &view.scope == seeded) {
                let mut view = View::empty(seeded.clone());
                view.revision = model
                    .views
                    .iter()
                    .map(|view| view.revision)
                    .max()
                    .unwrap_or(0)
                    + 1;
                model.views.push(view);
            }
            model.sequence += 1;
            let update = seed_receipt(&app, request, &model);
            drop(app.apply_workspace_model_update(update));
        }
        let members = &app
            .durable
            .channels
            .iter()
            .find(|entry| entry.id == channel)
            .unwrap()
            .cards;
        // Canonical order where its view places it; its local place
        // otherwise, after the sibling it followed here.
        let order = if elsewhere {
            vec![sibling, managed]
        } else {
            vec![managed, sibling]
        };
        assert_eq!(members, &order);
        assert!(
            !app.durable
                .channels
                .iter()
                .any(|entry| entry.id == other && entry.cards.contains(&managed)),
            "a fenced pane is not also shown where its view places it"
        );
        assert!(app.shared_views.attached.contains(&sibling));
        assert!(!app.shared_views.attached.contains(&managed));
        let card = app.card_state(managed).unwrap();
        assert!(card.existence.is_open());
        assert_eq!(card.kind, kept.kind, "the stale descriptor is not adopted");
        assert_eq!(card.title, kept.title);
        assert_eq!(card.width_fraction, kept.width_fraction);
        assert_eq!(
            app.chrome_ui.user_titles.get(&managed).map(String::as_str),
            Some("Kept user title")
        );
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
        assert!(
            app.persistent_workspace()
                .cards
                .iter()
                .any(|card| card.id == managed && card.kind == kept.kind),
            "the saved workspace keeps the fenced pane"
        );

        // Repeated snapshots, evidence matching only in part, and local
        // edits publish nothing for it.
        model.agents[0].session = Some(HostedSession::Terminal(partial.clone()));
        model.agents[0].console = Some(partial.clone());
        for _ in 0..2 {
            model.sequence += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
            assert!(app.shared_views.quarantined.contains(&managed));
        }
        app.card_state_mut(managed).unwrap().width_fraction = 0.9;
        app.publish_view_changes();
        // Deleting its channel would ask the daemon to close only the
        // sibling's session, never the fenced pane's unconfirmed one.
        assert_eq!(
            app.channel_sessions_to_close(&[sibling, managed]),
            vec![app.card_state(sibling).unwrap().kind.clone()]
        );
        let mentions = |edits: Vec<ModelEdit>| {
            assert!(!edits.iter().any(|edit| matches!(edit,
                ModelEdit::SeedView { panes, closed: removed, .. }
                    if removed.contains(&managed) || panes.iter().any(|pane| pane.id == managed))));
            edits
                .into_iter()
                .filter_map(|edit| match edit {
                    ModelEdit::ChangeView { scope, change, .. }
                        if change_mentions(&change, managed) =>
                    {
                        Some((scope, change))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        if close_it {
            // Closing it asks nothing of its agent. It leaves the view that
            // holds it, wherever this window showed it, and recently closed
            // can reopen it.
            drop(app.update(Message::CloseCard(managed)));
            assert!(
                app.terminal_close_state.intent.is_none(),
                "no terminal is stopped"
            );
            drop(app.update(Message::CommitClose(managed)));
            assert!(!app.card_state(managed).unwrap().existence.is_open());
            assert!(!app.workspace.order().any(|id| id == managed));
            assert!(app.card_state(sibling).unwrap().existence.is_open());
            assert!(
                app.recently_closed
                    .iter()
                    .any(|(card, _)| card.id == managed)
            );
            assert_eq!(
                mentions(drain(&published)),
                vec![(owner.clone(), Change::Remove { id: managed })]
            );
            // Snapshots that still hold the pane before the removal is
            // acknowledged neither reopen it nor remove it again.
            model.sequence += 1;
            drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
            app.publish_view_changes();
            assert!(!app.card_state(managed).unwrap().existence.is_open());
            assert!(mentions(drain(&published)).is_empty());
        }

        // Matching registry evidence ends the fence. An open fenced pane
        // takes the canonical descriptor; a closed one stays closed. The
        // updated agent provides the proof without rewriting the view.
        agent.session = Some(HostedSession::Terminal(current.clone()));
        agent.console = Some(current.clone());
        drop(app.apply_workspace_model_update(ModelUpdate::Changed {
            sequence: model.sequence + 1,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges {
                identity: Some(model.identity),
                effects: EditEffects {
                    agents: vec![agent.clone()],
                    ..EditEffects::default()
                },
                ..EdgeChanges::default()
            },
        }));
        app.publish_view_changes();
        assert!(app.shared_views.quarantined.is_empty());
        assert!(mentions(drain(&published)).is_empty());
        let card = app.card_state(managed).unwrap();
        if close_it {
            assert!(!card.existence.is_open(), "an explicit close is final");
            assert!(!app.workspace.order().any(|id| id == managed));
            continue;
        }
        assert!(card.existence.is_open());
        assert_eq!(card.kind, canonical.kind);
        assert_eq!(card.title, canonical.title);
        assert_eq!(
            card.width_fraction, canonical.width_fraction,
            "an edit made while fenced was never shared; the view's own wins"
        );
        let in_channel = |id: ChannelId| {
            app.durable
                .channels
                .iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .cards
                .contains(&managed)
        };
        assert_eq!(in_channel(channel), !elsewhere);
        assert_eq!(in_channel(other), elsewhere);
        assert_eq!(
            app.chrome_ui.user_titles.get(&managed).map(String::as_str),
            Some("Canonical user title")
        );
        assert!(app.shared_views.attached.contains(&managed));
    }
}

/// A managed terminal can fail to attach before a snapshot fences it, as
/// when the daemon is replaced while the app runs. Neither its body nor
/// any Retry route may reattach or relaunch its stale session.
#[test]
fn fenced_terminal_whose_attachment_failed_cannot_be_retried() {
    use crate::agent_execution::{Agent, HostedSession, Origin, Placement, Spec, Surface, Target};
    use crate::workspace_model::views::{Pane, Scope, View};
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let sibling = app.durable.cards[0].id;
    let CardKind::Terminal(mut registered) = super::super::tests::terminal_card_state().kind else {
        unreachable!()
    };
    registered.launch.working_directory = "/repo".into();
    let live = |boot: &str| TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("managed-host"),
        boot_id: crate::model::BootId::new(boot),
        host_incarnation: crate::model::HostIncarnation::new("managed-incarnation"),
    };
    registered.continuity = live("previous-boot");
    let mut current = registered.clone();
    current.continuity = live("current-boot");
    let agent = Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::User,
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: Target {
                repository: repository.clone(),
                directory: "/repo".into(),
                placement: Some(Placement::Channel(channel)),
            },
            surface: Surface::Terminal,
            model: None,
            permission_mode: None,
            reasoning_effort: None,
        },
        placement: Placement::Channel(channel),
        session: Some(HostedSession::Terminal(registered.clone())),
        console: Some(registered.clone()),
        created_ms: 0,
        closed: false,
    };
    let managed = CardId::from_uuid(agent.id.as_uuid());
    let mut kept = super::super::tests::terminal_card_state();
    kept.id = managed;
    kept.kind = CardKind::Terminal(registered);
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(kept);
    let mut local_channel = local(channel, project, "Channel", 0);
    local_channel.cards = vec![sibling, managed];
    local_channel.focused = Some(managed);
    durable.channels.push(local_channel);
    durable.active_channel = Some(channel);
    let mut model = registry(vec![shared(channel, &repository, "Channel", 0)]);
    model.views.push(View {
        scope: Scope::Channel(channel),
        revision: 3,
        panes: vec![Pane {
            id: managed,
            title: "Canonical title".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.8,
            kind: CardKind::Terminal(current),
            scope: Some("/repo".into()),
        }],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    });
    model.agents.push(agent);
    let _published = intercept_publishes(&mut app);
    drop(app.apply_workspace_model_update(connected(model)));
    assert!(app.shared_views.quarantined.contains(&managed));

    app.cards
        .insert(managed, CardRuntime::Failed("connection lost".into()));
    drop(app.update(Message::RetryCard(managed)));
    assert!(
        matches!(app.cards.get(&managed), Some(CardRuntime::Failed(_))),
        "Retry must leave a fenced pane as it is"
    );
    assert!(!app.terminal_start_in_flight(managed));
    assert!(!app.terminal_retry_pending(managed));
}

#[test]
fn unloaded_spawn_label_is_stable_across_opening_and_all_chrome_surfaces() {
    use crate::agent_execution::agent_label;
    let (mut app, agent, pane, destination) = unloaded_chat_label_fixture();
    assert!(
        app.adopt_execution_agent(&agent).is_none(),
        "unloaded agent waits for its accepted label"
    );
    assert!(app.card_state(pane.id).is_none());
    let label = agent_label(
        "reviewer",
        Some("Review the one-row cards\nKeep details available"),
    );
    // A publisher receipt can overtake the observer's label read. It
    // installs the canonical agent without exposing a provisional pane.
    app.workspace_model.agents.clear();
    let sequence = app.workspace_model.sequence + 1;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Committed {
            receipt: EditReceipt {
                identity: app.workspace_model.identity,
                sequence,
                effects: EditEffects {
                    agents: vec![agent.clone()],
                    ..Default::default()
                },
            },
            edit: ModelEdit::AgentsChanged,
            views: ViewChanges::default(),
        },
    ))));
    assert_eq!(app.workspace_model.sequence, sequence);
    assert!(
        app.workspace_model
            .agents
            .iter()
            .any(|held| held.id == agent.id)
    );
    assert!(app.card_state(pane.id).is_none());
    // Metadata alone retries adoption, even though the canonical edge is
    // already installed and the model sequence does not advance again.
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::AgentLabels(vec![(agent.id, label.clone())]),
    ))));
    assert_eq!(app.workspace_model.sequence, sequence);
    assert!(
        app.chat_start_pending(pane.id),
        "the chat is still unloaded"
    );
    assert_eq!(
        app.card_display_title(app.card_state(pane.id).unwrap()),
        label
    );
    // A restored source descriptor can still carry the old provider
    // default. Accepted identity wins without loading the conversation.
    app.card_state_mut(pane.id).unwrap().title = crate::agent::Provider::Claude.chat_title().into();
    assert_eq!(
        app.card_display_title(app.card_state(pane.id).unwrap()),
        label
    );
    drop(app.sync_chrome());
    assert_eq!(
        app.card_chrome[&pane.id].title, label,
        "tabs and overflow use shared chrome"
    );
    drop(app.select_channel(destination));
    drop(app.focus_workspace_card(pane.id));
    drop(app.sync_window_title());
    assert!(
        app.core.window.header_title.contains(&label),
        "window title follows the same label"
    );
    assert!(
        !app.apply_reported_title(pane.id, "Review the one-row cards".into()),
        "opening may not replace spawn identity"
    );
    assert_eq!(
        app.card_display_title(app.card_state(pane.id).unwrap()),
        label
    );
    app.chrome_ui
        .user_titles
        .insert(pane.id, "My reviewer".into());
    assert_eq!(
        app.card_display_title(app.card_state(pane.id).unwrap()),
        "My reviewer"
    );
    app.chrome_ui.user_titles.remove(&pane.id);
    let CardKind::Chat(current) = &mut app.card_state_mut(pane.id).unwrap().kind else {
        unreachable!()
    };
    current.id = TerminalId::new();
    assert!(app.apply_reported_title(pane.id, "Replacement conversation".into()));
    assert_eq!(
        app.card_display_title(app.card_state(pane.id).unwrap()),
        "Replacement conversation"
    );
}

/// #3095: an agent's card, and the pane a window wrote for it, were made
/// before the provider named the agent's Codex thread. The card learns the
/// ID once the agent holds it, whether or not the pane does yet; an agent
/// descriptor that differs in more than the ID changes nothing.
#[test]
fn an_existing_agent_card_learns_the_thread_its_agent_names() {
    use crate::agent_execution::HostedSession;
    for shown_by_pane in [false, true] {
        let (mut app, mut agent, mut pane, destination) = unloaded_chat_label_fixture();
        let Some(HostedSession::Chat(mut unnamed)) = agent.session.clone() else {
            unreachable!()
        };
        unnamed.launch.provider = crate::agent::Provider::Codex;
        unnamed.launch.recipe.program = "codex".into();
        unnamed.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
        let proof = unnamed.proof.clone().unwrap();
        assert!(unnamed.claim_owned_codex_listener(Path::new("/run/fixture"), &proof));
        agent.spec.provider = crate::agent::Provider::Codex;
        agent.session = Some(HostedSession::Chat(unnamed.clone()));
        pane.kind = CardKind::Chat(unnamed.clone());
        if shown_by_pane {
            app.workspace_model.views = vec![crate::workspace_model::views::View {
                scope: crate::agent_execution::Placement::Channel(destination),
                revision: 9,
                panes: vec![pane.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }];
        }
        app.workspace_model.agents = vec![agent.clone()];
        app.chrome_ui
            .agent_labels
            .insert(agent.id, "Agent task".into());
        assert!(app.adopt_execution_agent(&agent).is_some());
        let card = pane.id;
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(unnamed.clone())
        );

        // Only a different conversation's descriptor: the card keeps its own.
        let mut other = unnamed.clone();
        other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        other.owned_codex_listener = None;
        agent.session = Some(HostedSession::Chat(other));
        app.workspace_model.agents = vec![agent.clone()];
        assert!(app.adopt_execution_agent(&agent).is_none());
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(unnamed.clone())
        );

        let mut named = unnamed.clone();
        named.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        named.native_continuity = crate::chat::NativeContinuity::Durable {
            provider_version: "0.157.1".into(),
        };
        agent.session = Some(HostedSession::Chat(named.clone()));
        app.workspace_model.agents = vec![agent.clone()];
        assert!(app.adopt_execution_agent(&agent).is_some());
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(named.clone()),
            "the card takes the agent's thread"
        );
        drop(app.reconcile_workspace_model());
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(named),
            "a pane without the ID does not take it back"
        );
    }
}

/// #3095: a new card made from a pane that lacks the thread its agent names
/// takes the agent's ID. A Claude pane without its agent's ID may show a
/// cleared conversation, so its card keeps the pane's descriptor.
#[test]
fn a_new_agent_card_takes_only_the_codex_thread_its_pane_lacks() {
    use crate::agent_execution::HostedSession;
    for codex in [true, false] {
        let (mut app, mut agent, mut pane, destination) = unloaded_chat_label_fixture();
        let Some(HostedSession::Chat(mut unnamed)) = agent.session.clone() else {
            unreachable!()
        };
        if codex {
            unnamed.launch.provider = crate::agent::Provider::Codex;
            unnamed.launch.recipe.program = "codex".into();
            unnamed.launch.recipe.arguments = vec!["--remote".into(), "unix://".into()];
            let proof = unnamed.proof.clone().unwrap();
            assert!(unnamed.claim_owned_codex_listener(Path::new("/run/fixture"), &proof));
            agent.spec.provider = crate::agent::Provider::Codex;
        } else {
            unnamed.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        }
        unnamed.launch.session_id = None;
        let mut named = unnamed.clone();
        named.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
        if codex {
            named.native_continuity = crate::chat::NativeContinuity::Durable {
                provider_version: "0.157.1".into(),
            };
        }
        assert!(crate::chat::is_confirmed_identity_update(&unnamed, &named));
        agent.session = Some(HostedSession::Chat(named.clone()));
        pane.kind = CardKind::Chat(unnamed.clone());
        app.workspace_model.views = vec![crate::workspace_model::views::View {
            scope: crate::agent_execution::Placement::Channel(destination),
            revision: 9,
            panes: vec![pane.clone()],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        }];
        app.workspace_model.agents = vec![agent.clone()];
        app.chrome_ui
            .agent_labels
            .insert(agent.id, "Agent task".into());
        assert!(app.adopt_execution_agent(&agent).is_some());
        assert_eq!(
            app.card_state(pane.id).unwrap().kind,
            CardKind::Chat(if codex { named } else { unnamed }),
            "codex: {codex}"
        );
    }
}

#[test]
fn unloaded_spawn_label_reaches_the_sidebar_attention_row_without_a_model_change() {
    use crate::agent_execution::{Placement, agent_label};
    let (mut app, mut agent, mut pane, _) = unloaded_chat_label_fixture();
    let project = app.sidebar_model.projects[0].id;
    let worktree = crate::model::WorktreeId::new();
    let path = PathBuf::from("/repo");
    app.sidebar_model.projects[0]
        .worktrees
        .push(crate::sidebar::SidebarWorktree::from_durable(
            worktree,
            path.clone(),
            Some("main".into()),
        ));
    let placement = Placement::Worktree {
        repository: agent.spec.target.repository.clone(),
        path: path.clone(),
    };
    agent.placement = placement.clone();
    agent.spec.target.placement = Some(placement.clone());
    pane.title = crate::agent::Provider::Claude.chat_title().into();
    pane.scope = Some(path.clone());
    app.workspace_model.channels.clear();
    app.workspace_model.views = vec![crate::workspace_model::views::View {
        scope: placement,
        revision: 9,
        panes: vec![pane.clone()],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    }];
    app.workspace_model.agents = vec![agent.clone()];
    Arc::make_mut(&mut app.durable).channels.clear();
    let label = agent_label("reviewer", Some("Review the one-row cards"));
    app.chrome_ui.agent_labels.insert(agent.id, label.clone());
    assert!(app.adopt_execution_agent(&agent).is_some());
    Arc::make_mut(&mut app.durable)
        .card_scopes
        .insert(pane.id, path);
    app.sidebar_state
        .observe_agent_update(pane.id, project, worktree);
    drop(
        app.update(Message::Sidebar(crate::sidebar::SidebarAction::SetFilter(
            crate::sidebar::SidebarFilter::Attention,
        ))),
    );
    app.refresh_sidebar_channels();
    let row_title = |app: &Cagents| {
        app.sidebar_model
            .projects
            .iter()
            .flat_map(|project| &project.panes)
            .find(|row| row.id == pane.id)
            .expect("the unloaded unchanneled agent has an attention row")
            .title
            .clone()
    };
    assert!(app.chat_start_pending(pane.id));
    assert_eq!(row_title(&app), label);

    // A restored pane may arrive before accepted metadata. Its row must
    // refresh even when the label is the only new observation.
    app.chrome_ui.agent_labels.remove(&agent.id);
    app.card_state_mut(pane.id).unwrap().title = pane.title.clone();
    app.refresh_attention_card_rows();
    assert_eq!(row_title(&app), crate::workspace_model::NEW_CHAT);
    let sequence = app.workspace_model.sequence;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::AgentLabels(vec![(agent.id, label.clone())]),
    ))));
    assert_eq!(app.workspace_model.sequence, sequence);
    assert_eq!(row_title(&app), label);
    assert!(app.chat_start_pending(pane.id));
    assert!(!app.apply_reported_title(pane.id, "Review the one-row cards".into()));
    app.refresh_attention_card_rows();
    assert_eq!(row_title(&app), label);

    drop(app.update_chrome(super::super::chrome_ui::Action::Rename(pane.id)));
    drop(
        app.update_chrome(super::super::chrome_ui::Action::RenameChanged(
            "My reviewer".into(),
        )),
    );
    drop(app.update_chrome(super::super::chrome_ui::Action::RenameSubmit));
    assert_eq!(row_title(&app), "My reviewer");
    app.chrome_ui.user_titles.remove(&pane.id);
    let CardKind::Chat(current) = &mut app.card_state_mut(pane.id).unwrap().kind else {
        unreachable!()
    };
    current.id = TerminalId::new();
    assert!(app.apply_reported_title(pane.id, "Replacement conversation".into()));
    app.refresh_attention_card_rows();
    assert_eq!(row_title(&app), "Replacement conversation");
}

#[test]
fn attention_unpublished_managed_adoption_requires_complete_source_proof() {
    let (mut app, mut agent, _, _) = managed_display_fixture();
    app.workspace_model.views.clear();
    let crate::agent_execution::HostedSession::Terminal(source) = agent.session.as_mut().unwrap()
    else {
        panic!("terminal fixture");
    };
    source.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new(""),
        boot_id: crate::model::BootId::new(""),
        host_incarnation: crate::model::HostIncarnation::new(""),
    };
    agent.console.as_mut().unwrap().continuity = source.continuity.clone();
    app.workspace_model.agents = vec![agent.clone()];
    let original = app.durable.clone();
    let count = app.cards.len();
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent(&agent).is_none());
    assert!(Arc::ptr_eq(&original, &app.durable));
    assert_eq!(app.cards.len(), count);
    assert!(
        app.card_state(CardId::from_uuid(agent.id.as_uuid()))
            .is_none()
    );
}

#[test]
fn attention_first_model_sync_adopts_current_managed_membership_before_stale_placement() {
    for worktree in [false, true] {
        let (mut app, agent, pane, destination) = managed_display_fixture();
        let original = agent.channel().unwrap();
        if worktree {
            app.workspace_model.views[1].scope = crate::agent_execution::Placement::Worktree {
                repository: agent.spec.target.repository.clone(),
                path: "/repo".into(),
            };
        }
        let incoming = std::mem::take(&mut app.workspace_model).into_model();
        drop(app.apply_workspace_model_update(connected(incoming)));
        let target = app
            .card_state(pane.id)
            .expect("first incoming snapshot adopted its exact managed pane");
        assert_eq!(target.kind, pane.kind);
        assert_eq!(target.title, pane.title);
        assert!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == original)
                .unwrap()
                .cards
                .is_empty()
        );
        if worktree {
            assert!(
                !app.durable
                    .channels
                    .iter()
                    .any(|channel| channel.cards.contains(&pane.id))
            );
            assert_eq!(
                app.durable.card_scopes.get(&pane.id),
                Some(&PathBuf::from("/repo"))
            );
        } else {
            assert!(
                app.durable
                    .channels
                    .iter()
                    .find(|channel| channel.id == destination)
                    .unwrap()
                    .cards
                    .contains(&pane.id)
            );
        }
        assert_eq!(
            app.workspace_model.agents[0], agent,
            "display adoption preserves immutable launch and execution ownership"
        );
    }
}

#[test]
fn attention_first_model_sync_relocates_existing_exact_managed_runtime_without_rehosting() {
    let (mut app, agent, pane, destination) = managed_display_fixture();
    let mut original_only = app.workspace_model.clone();
    original_only.views.clear();
    let display = crate::workspace_model::views::managed_display(&original_only, &agent).unwrap();
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent_display(&agent, display).is_some());
    let runtime = app.cards.remove(&pane.id).unwrap();
    app.cards.insert(pane.id, runtime);
    let actor = app.card_state(pane.id).unwrap().kind.clone();
    drop(app.reconcile_workspace_model());
    assert_eq!(app.card_state(pane.id).unwrap().kind, actor);
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Loading)
    ));
    assert!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == destination)
            .unwrap()
            .cards
            .contains(&pane.id)
    );
    assert!(
        !app.durable
            .channels
            .iter()
            .find(|channel| channel.id == agent.channel().unwrap())
            .unwrap()
            .cards
            .contains(&pane.id)
    );
}

#[test]
fn repository_refresh_projects_managed_adoptions_outside_its_repository() {
    let (mut app, agent, pane, destination) = managed_display_fixture();
    let mut original_only = app.workspace_model.clone();
    original_only.views.clear();
    let display = crate::workspace_model::views::managed_display(&original_only, &agent).unwrap();
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Agent task".into());
    assert!(app.adopt_execution_agent_display(&agent, display).is_some());
    app.shared_views.initialize(
        crate::workspace_model::views::Scope::Channel(destination),
        vec![pane.clone()],
    );
    let actor = app.card_state(pane.id).unwrap().kind.clone();
    assert_ne!(app.card_state(pane.id).unwrap().title, pane.title);
    drop(app.reconcile_workspace_model_for_repository(Path::new("/unrelated")));
    let current = app.card_state(pane.id).unwrap();
    assert_eq!(current.kind, actor);
    assert_eq!(current.title, pane.title);
    assert_eq!(current.width_fraction, pane.width_fraction);
    assert!(
        app.durable
            .channels
            .iter()
            .any(|channel| channel.id == destination && channel.cards.contains(&pane.id))
    );
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Loading)
    ));
}

#[test]
fn repository_refresh_relocates_managed_display_into_a_worktree_without_changing_its_source() {
    use crate::workspace_model::views::{Pane, Scope, View};
    let (mut app, agent, mut pane, unrelated) = managed_display_fixture();
    let mut original_only = app.workspace_model.clone();
    original_only.views.clear();
    let display = crate::workspace_model::views::managed_display(&original_only, &agent).unwrap();
    assert!(app.adopt_execution_agent_display(&agent, display).is_some());
    let source = app.card_state(pane.id).unwrap().kind.clone();
    let path = PathBuf::from("/repo/relocated-worktree");
    let scope = Scope::Worktree {
        repository: agent.spec.target.repository.clone(),
        path: path.clone(),
    };
    pane.scope = Some(path.clone());
    app.workspace_model.views[1].scope = scope.clone();
    app.workspace_model.views[1].panes = vec![pane.clone()];
    let sentinel = app.workspace.focused().unwrap();
    assert_ne!(sentinel, pane.id);
    let sentinel_pane = Pane::from_card(
        app.card_state(sentinel).unwrap(),
        app.durable.card_scopes.get(&sentinel).cloned(),
    )
    .unwrap();
    let mut unrelated_view = View::empty(unrelated);
    unrelated_view.panes.push(sentinel_pane.clone());
    app.workspace_model.views.push(unrelated_view);
    let channel = Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == unrelated)
        .unwrap();
    channel.cards = vec![sentinel];
    channel.focused = Some(sentinel);
    app.shared_views
        .initialize(Scope::Channel(unrelated), vec![sentinel_pane]);
    app.sidebar_model.projects[0]
        .worktrees
        .push(crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            path.clone(),
            Some("relocated".into()),
        ));
    app.known_worktree_roots.insert(path.clone());
    app.shared_views
        .initialize(scope.clone(), vec![pane.clone()]);
    Arc::make_mut(&mut app.durable).active_channel = Some(unrelated);
    let before = (
        app.workspace.focused(),
        app.workspace.camera().offset(),
        app.workspace.order().collect::<Vec<_>>(),
    );
    let (tx, rx) = test_model_channel();
    app.workspace_model_tx = tx;

    drop(app.reconcile_workspace_model_for_repository(Path::new("/unrelated")));

    let current = app.card_state(pane.id).unwrap();
    assert_eq!(current.kind, source);
    assert_eq!(current.title, pane.title);
    assert_eq!(current.width_fraction, pane.width_fraction);
    assert_eq!(app.durable.card_scopes.get(&pane.id), Some(&path));
    assert_eq!(app.worktree_owners.get(&pane.id), Some(&path));
    assert!(
        app.durable
            .channels
            .iter()
            .all(|channel| !channel.cards.contains(&pane.id))
    );
    assert!(matches!(
        app.cards.get(&pane.id),
        Some(CardRuntime::Loading)
    ));
    assert_eq!(app.durable.active_channel, Some(unrelated));
    assert_eq!(
        (
            app.workspace.focused(),
            app.workspace.camera().offset(),
            app.workspace.order().collect::<Vec<_>>()
        ),
        before
    );
    assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|edit|
        matches!(edit, ModelEdit::ChangeView { scope: edited, .. } | ModelEdit::SeedView { scope: edited, .. } if edited == scope)));
}

#[test]
fn observed_managed_terminal_exit_projects_without_live_adoption_or_relaunch() {
    for relaunch_available in [false, true] {
        let (mut app, agent, mut pane, destination) = managed_display_fixture();
        let CardKind::Terminal(session) = &mut pane.kind else {
            unreachable!()
        };
        let exit = crate::model::TerminalExit {
            code: Some(1),
            signal: None,
            occurred_at_unix_ms: 1,
        };
        session.continuity = if relaunch_available {
            TerminalContinuity::RelaunchAvailable {
                recipe: session.launch.clone(),
                last_exit: Some(exit),
            }
        } else {
            TerminalContinuity::Exited { last_exit: exit }
        };
        app.workspace_model.views[1].panes[0] = pane.clone();
        assert!(
            crate::workspace_model::views::managed_display(&app.workspace_model, &agent).is_none(),
            "an ended terminal grants no live adoption authority"
        );
        let incoming = std::mem::take(&mut app.workspace_model).into_model();
        let published = intercept_publishes(&mut app);
        drop(app.apply_workspace_model_update(connected(incoming.clone())));
        // An ended pane cannot use eager live-agent adoption. If a scope
        // requires local migration, settle its actual seed request.
        let requests: Vec<_> = std::iter::from_fn(|| published.try_recv_request().ok()).collect();
        for request in requests {
            if matches!(&request.edit, ModelEdit::SeedView { scope, .. }
                if incoming.views.iter().any(|view| &view.scope == scope))
            {
                let update = seed_receipt(&app, request, &incoming);
                drop(app.apply_workspace_model_update(update));
            }
        }
        assert!(
            app.shared_views.quarantined.is_empty() && app.shared_views.blocked.is_empty(),
            "a normal console exit must not fence its pane or channel"
        );
        assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
        assert!(matches!(
            app.cards.get(&pane.id),
            Some(CardRuntime::Completed)
        ));
        assert!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == destination)
                .unwrap()
                .cards
                .contains(&pane.id)
        );
        assert_eq!(app.workspace_model.agents[0], agent);
    }
}

#[test]
fn ended_managed_terminal_cannot_substitute_another_launch_recipe() {
    for changed in ["launch", "restart"] {
        let (mut app, _, _, _) = managed_display_fixture();
        let CardKind::Terminal(session) = &mut app.workspace_model.views[1].panes[0].kind else {
            unreachable!()
        };
        let mut recipe = session.launch.clone();
        if changed == "launch" {
            session.launch.working_directory = "/replacement".into();
            recipe = session.launch.clone();
        } else {
            recipe.program = "replacement".into();
        }
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: Some(crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            }),
        };
        let incoming = std::mem::take(&mut app.workspace_model).into_model();
        drop(app.apply_workspace_model_update(connected(incoming)));
        assert!(!app.shared_views.quarantined.is_empty());
        assert!(
            app.durable
                .channels
                .iter()
                .all(|channel| channel.cards.is_empty())
        );
    }
}

#[test]
fn attention_model_sync_never_recreates_removed_replaced_or_ambiguous_managed_panes_at_old_target()
{
    for state in ["removed", "replaced", "ambiguous"] {
        let (mut app, _, pane, _) = managed_display_fixture();
        match state {
            "removed" => app.workspace_model.views[1].panes.clear(),
            "replaced" => {
                let CardKind::Terminal(session) = &mut app.workspace_model.views[1].panes[0].kind
                else {
                    unreachable!()
                };
                session.id = TerminalId::new();
            }
            _ => {
                let mut duplicate = app.workspace_model.views[1].clone();
                duplicate.scope = crate::agent_execution::Placement::Channel(ChannelId::new());
                app.workspace_model.views.push(duplicate);
            }
        }
        let incoming = std::mem::take(&mut app.workspace_model).into_model();
        drop(app.apply_workspace_model_update(connected(incoming)));
        assert!(
            app.card_state(pane.id).is_none(),
            "{state} canonical evidence cannot fall back to the original placement"
        );
        assert!(
            !app.durable
                .channels
                .iter()
                .any(|channel| channel.cards.contains(&pane.id))
        );
        if state != "removed" {
            assert!(
                app.shared_views.quarantined.contains(&pane.id),
                "ordinary projection must not bypass the managed replacement/ambiguity fence"
            );
        }
    }
}

/// Whether a view edit acts on this pane, rather than anchoring beside it.
fn change_mentions(change: &crate::workspace_model::views::Change, card: CardId) -> bool {
    change.pane_id() == card
}

/// A window whose project is keyed the way a real one is: by the common Git
/// directory, which is what `ProjectState.repository` holds and therefore
/// what the shared model keys a channel on. Keying the fixture on the work
/// tree instead is what let a channel that no window could adopt pass every
/// test in this module.
fn app_with_project() -> (Cagents, ProjectId, PathBuf) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let repository = PathBuf::from("/repo/.git");
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    ));
    (app, project, repository)
}

fn shared(id: ChannelId, repository: &Path, title: &str, ordinal: u32) -> ModelChannel {
    ModelChannel {
        title_source: Default::default(),
        id,
        repository: repository.to_path_buf(),
        title: title.to_owned(),
        ordinal,
        checkout: None,
        internal: false,
        agent_title: None,
    }
}

fn local(id: ChannelId, project: ProjectId, title: &str, ordinal: u32) -> ProjectChannel {
    ProjectChannel {
        title_source: Default::default(),
        id,
        project_id: project,
        title: title.to_owned(),
        ordinal,
        shared: false,
        cards: Vec::new(),
        focused: None,
        checkout: None,
    }
}

/// A registry with an identity and the channels it holds, as a window that
/// has reconciled against it would have recorded.
fn registry(channels: Vec<ModelChannel>) -> WorkspaceModel {
    WorkspaceModel {
        project_order: Vec::new(),
        browser_agents: Vec::new(),
        navigation_orders: Vec::new(),
        identity: uuid::Uuid::new_v4(),
        sequence: channels.len() as u64,
        projects: Vec::new(),
        channels,
        closed_projects: Vec::new(),
        views: Vec::new(),
        agents: Vec::new(),
    }
}

fn create_channel_edit(channel: &ModelChannel) -> ModelEdit {
    ModelEdit::CreateChannel {
        id: channel.id,
        repository: channel.repository.clone(),
        title: channel.title.clone(),
        title_source: channel.title_source,
        checkout: channel.checkout.clone(),
    }
}

fn channel_effect(channel: ModelChannel) -> EditEffects {
    EditEffects {
        channels: vec![channel],
        ..Default::default()
    }
}

fn rank_receipt(app: &Cagents, id: ChannelId, ordinal: u32, sequence: u64) -> ModelUpdate {
    let local = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .unwrap();
    let repository = &app
        .sidebar_model
        .project(local.project_id)
        .unwrap()
        .repository;
    let mut row = shared(id, repository, &local.title, ordinal);
    row.title_source = local.title_source;
    row.checkout = local.checkout.clone();
    published(
        create_channel_edit(&row).into(),
        EditReceipt {
            identity: app.workspace_model.identity,
            sequence,
            effects: channel_effect(row),
        },
        vec![],
    )
}

fn view_receipt(request: ModelRequest, model: &WorkspaceModel, before: Option<u64>) -> ModelUpdate {
    use crate::workspace_model::delta::ViewRevision;
    let scope = match &request.edit {
        ModelEdit::ChangeView { scope, .. } | ModelEdit::SeedView { scope, .. } => scope.clone(),
        _ => panic!("the publisher sent a view edit"),
    };
    let view = model.views.iter().find(|view| view.scope == scope).unwrap();
    let effects = if Some(view.revision) == before {
        EditEffects::default()
    } else {
        EditEffects {
            views: vec![ViewRevision {
                scope,
                before,
                after: Some(view.revision),
            }],
            ..Default::default()
        }
    };
    published(
        request,
        EditReceipt {
            identity: model.identity,
            sequence: model.sequence,
            effects,
        },
        vec![view.clone()],
    )
}

fn seed_receipt(app: &Cagents, request: ModelRequest, model: &WorkspaceModel) -> ModelUpdate {
    let ModelEdit::SeedView { scope, .. } = &request.edit else {
        panic!("the publisher sent a view seed");
    };
    let before = app
        .workspace_model
        .views
        .iter()
        .find(|view| &view.scope == scope);
    view_receipt(request, model, before.map(|view| view.revision))
}

fn observed_project(
    model: &WorkspaceModel,
    sequence: u64,
    repository: &Path,
    name: &str,
    kind: ProjectKind,
    reopen: bool,
) -> ModelUpdate {
    let edit = if reopen {
        ModelEdit::ReopenProject {
            repository: repository.into(),
            name: name.into(),
            kind,
        }
    } else {
        ModelEdit::OpenProject {
            repository: repository.into(),
            name: name.into(),
            kind,
        }
    };
    observed(
        model,
        sequence,
        edit,
        EditEffects {
            projects: vec![ModelProject {
                repository: repository.into(),
                name: name.into(),
                kind,
                ordinal: 1,
            }],
            ..Default::default()
        },
    )
}

#[test]
fn delta_channel_titles_save_once_per_burst_and_keep_canonical_names() {
    use crate::workspace_model::views::View;
    for committed in [false, true] {
        let (mut app, project, repository) = app_with_project();
        let channel = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(local(channel, project, "Original", 0));
        app.workspace_model = registry(vec![shared(channel, &repository, "Original", 0)]).into();
        app.workspace_model.views.push(View::empty(channel));
        let identity = app.workspace_model.identity;
        let before = app.durable.clone();
        let generation = app.navigation_save_generation;
        let saved = super::super::terminal_output_tests::persists();
        for index in 0..5 {
            let sequence = 10 + index;
            let title = format!("Renamed {index}");
            let edit = ModelEdit::RetitleChannel {
                id: channel,
                title: title.clone(),
            };
            let effects = EditEffects {
                channels: vec![shared(channel, &repository, &title, 0)],
                ..Default::default()
            };
            let update = if committed {
                ModelUpdate::Committed {
                    receipt: EditReceipt {
                        identity,
                        sequence,
                        effects,
                    },
                    edit,
                    views: ViewChanges::default(),
                }
            } else {
                ModelUpdate::Changed {
                    sequence,
                    edit,
                    changes: EdgeChanges {
                        identity: Some(identity),
                        effects,
                        ..Default::default()
                    },
                }
            };
            drop(app.apply_workspace_model_update(update));
            assert_eq!(app.workspace_model.channel(channel).unwrap().title, title);
            assert_eq!(app.durable.channels[0].title, title);
            assert!(
                app.navigation_save.is_some(),
                "the canonical title is saved soon"
            );
        }
        assert_eq!(app.navigation_save_generation, generation.wrapping_add(1));
        assert_eq!(super::super::terminal_output_tests::persists(), saved);
        assert_eq!(app.durable.cards, before.cards);
        assert_eq!(app.durable.card_scopes, before.card_scopes);
        // A rejected suggestion's request text is not canonical. Empty
        // effects preserve the manually chosen name on both paths.
        let edit = ModelEdit::SuggestChannelTitle {
            id: channel,
            title: "Refused suggestion".into(),
            source: crate::model::ChannelTitleSource::Provider,
        };
        let update = if committed {
            ModelUpdate::Committed {
                receipt: EditReceipt {
                    identity,
                    sequence: 15,
                    effects: EditEffects::default(),
                },
                edit,
                views: ViewChanges::default(),
            }
        } else {
            ModelUpdate::Changed {
                sequence: 15,
                edit,
                changes: EdgeChanges {
                    identity: Some(identity),
                    ..Default::default()
                },
            }
        };
        drop(app.apply_workspace_model_update(update));
        assert_eq!(app.durable.channels[0].title, "Renamed 4");
        assert_eq!(app.navigation_save_generation, generation.wrapping_add(1));
    }
}

#[test]
fn a_closed_identity_baseline_runs_the_restore_ready_empty_channel_sweep() {
    use crate::workspace_model::views::View;
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(local(channel, project, "", 0));
    app.workspace_model = WorkspaceModel::default().into();
    let requests = intercept_publishes(&mut app);
    app.allow_empty_channel_sweep();
    assert_eq!(app.channel_ui.sweep, super::super::channel_ui::Sweep::Ready);
    // Untitled: a name the person gave would keep it.
    let mut model = registry(vec![shared(channel, &repository, "", 0)]);
    model.views.push(View::empty(channel));
    let home = crate::workspace_model::ChannelIncarnation {
        registry: model.identity,
        channel,
        creation_ordinal: 0,
    };
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            proof: None,
            model,
            closed: vec![],
        }),
    );
    assert_eq!(app.channel_ui.sweep, super::super::channel_ui::Sweep::Done);
    assert!(drain(&requests).iter().any(|edit| matches!(
        edit,
        ModelEdit::RetireUnnamedChannel { home: actual, expected_view_revision: 0 }
            if *actual == home
    )));
}

#[test]
fn a_reconnecting_window_applies_a_missed_project_close() {
    let (mut app, project, repository) = app_with_project();
    let mut model = registry(Vec::new());
    model.closed_projects.push(repository.clone());
    drop(app.apply_workspace_model_update(connected(model)));
    assert!(app.project_ui.closing.contains_key(&project));
    let generation = app.project_ui.close_generation[&project];
    drop(
        app.handle_project_action(super::super::project_ui::Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(super::super::project_ui::ProjectSessionClosure::for_roots(
                vec![repository.clone()],
            )),
        )),
    );
    assert!(app.sidebar_model.project(project).is_none());
    assert!(app.project_ui.closed.contains(&repository));
}

#[test]
fn a_late_close_callback_cannot_override_a_reopen() {
    let (mut app, project, repository) = app_with_project();
    let mut model = registry(Vec::new());
    model.sequence = 1;
    model.closed_projects.push(repository.clone());
    drop(app.apply_workspace_model_update(connected(model)));
    assert!(app.project_ui.closing.contains_key(&project));
    let generation = app.project_ui.close_generation[&project];

    let reopened = observed_project(
        &app.workspace_model,
        2,
        &repository,
        "repo",
        ProjectKind::Git,
        true,
    );
    drop(app.apply_workspace_model_update(reopened));
    let closed = observed(
        &app.workspace_model,
        1,
        ModelEdit::CloseProject {
            repository: repository.clone(),
        },
        EditEffects {
            removed_projects: vec![repository.clone()],
            ..Default::default()
        },
    );
    drop(app.apply_workspace_model_update(closed));
    drop(
        app.handle_project_action(super::super::project_ui::Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(super::super::project_ui::ProjectSessionClosure::for_roots(
                vec![repository.clone()],
            )),
        )),
    );
    assert!(app.sidebar_model.project(project).is_some());
    assert!(!app.project_ui.closed.contains(&repository));
}

fn project_close_at(
    identity: uuid::Uuid,
    through: u64,
) -> crate::workspace_model::ProjectCloseObservation {
    crate::workspace_model::ProjectCloseObservation {
        registry: identity,
        through,
    }
}

/// Installs the selected close on a window that completed the picker read.
fn picked_project_reopen(
    app: &mut Cagents,
    project: ProjectId,
    repository: &Path,
    observed: crate::workspace_model::ProjectCloseObservation,
) {
    app.project_ui.reopening.insert(
        project,
        super::super::project_ui::ProjectReopenTarget {
            repository: repository.to_path_buf(),
            observed: Some(observed),
        },
    );
}

#[test]
fn an_unchanged_explicit_open_acknowledges_the_pending_reopen() {
    let (mut app, project, repository) = app_with_project();
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        kind: Default::default(),
        repository: repository.clone(),
        name: "repo".into(),
        ordinal: 1,
    });
    drop(app.apply_workspace_model_update(connected(model.clone())));
    let requests = intercept_publishes(&mut app);
    picked_project_reopen(
        &mut app,
        project,
        &repository,
        project_close_at(model.identity, 0),
    );
    app.publish_project_opened(project);
    let request = requests.try_recv_request().unwrap();
    drop(app.apply_workspace_model_update(published(
        request,
        EditReceipt {
            identity: model.identity,
            sequence: model.sequence,
            effects: EditEffects {
                projects: model.projects,
                ..Default::default()
            },
        },
        vec![],
    )));
    assert!(!app.project_ui.is_reopening(&repository));
    assert!(app.sidebar_model.project(project).is_some());
}

#[test]
fn an_observed_reopen_cancels_an_outstanding_publication_for_the_previous_close() {
    for through_picker in [true, false] {
        let (mut app, project, repository) = app_with_project();
        let mut closed = registry(Vec::new());
        closed.sequence = 2;
        closed.closed_projects.push(repository.clone());
        // As after a successful picker read, the sidebar holds the provisional
        // open while the shared model still holds the original close.
        assert!(app.install_workspace_model_snapshot(closed.clone()));
        let requests = intercept_publishes(&mut app);
        let observed = app.project_close_observations()[&repository].unwrap();
        if through_picker {
            picked_project_reopen(&mut app, project, &repository, observed);
            app.publish_project_opened(project);
        } else {
            let remote = held_project(&repository);
            assert!(app.publish_picked_project(
                repository.clone(),
                remote.name,
                remote.kind,
                Some(observed),
                None,
            ));
        }
        let pending = requests.try_recv_request().expect("queued explicit reopen");
        let request = pending.reopen.as_ref().unwrap();

        let mut reopened = closed.clone();
        reopened.closed_projects.clear();
        reopened.projects.push(held_project(&repository));
        reopened.sequence = 1;
        drop(app.apply_workspace_model_update(connected(reopened.clone())));
        assert!(
            !request.cancelled.is_cancelled(),
            "a stale read proves no reopen"
        );
        assert_eq!(app.project_ui.is_reopening(&repository), through_picker);
        reopened.sequence = 3;
        drop(app.apply_workspace_model_update(connected(reopened)));
        assert!(request.cancelled.is_cancelled());
        assert!(!app.project_ui.is_reopening(&repository));

        closed.sequence = 4;
        drop(app.apply_workspace_model_update(connected(closed.clone())));
        assert!(app.project_ui.closed.contains(&repository));
        assert!(app.workspace_model.project(&repository).is_none());
        // A successor registry must not rebind a request whose original close
        // was already superseded.
        closed.identity = uuid::Uuid::new_v4();
        drop(app.apply_workspace_model_update(connected(closed)));
        assert!(
            drain(&requests)
                .iter()
                .all(|edit| !matches!(edit, ModelEdit::ReopenProject { .. }))
        );
    }
}

#[test]
fn an_outstanding_project_reopen_cannot_lift_a_replacement_registrys_tombstone() {
    for successor_closed in [true, false] {
        let (mut app, project, repository) = app_with_project();
        let mut old = registry(Vec::new());
        old.sequence = 1;
        old.closed_projects.push(repository.clone());
        assert!(app.install_workspace_model_snapshot(old.clone()));
        let requests = intercept_publishes(&mut app);
        let observed = app.project_close_observations()[&repository].unwrap();
        picked_project_reopen(&mut app, project, &repository, observed);
        app.publish_project_opened(project);
        let previous = requests.try_recv_request().unwrap();
        let previous_reopen = Arc::clone(previous.reopen.as_ref().unwrap());

        let mut successor = registry(Vec::new());
        if successor_closed {
            successor.closed_projects.push(repository.clone());
        }
        drop(app.apply_workspace_model_update(connected(successor.clone())));
        assert!(previous_reopen.cancelled.is_cancelled());
        assert!(!app.project_ui.is_reopening(&repository));
        let edits = drain(&requests);
        if successor_closed {
            assert!(edits.is_empty(), "{edits:?}");
            assert!(app.project_ui.closed.contains(&repository));
        } else {
            assert!(
                matches!(edits.as_slice(), [ModelEdit::OpenProject { repository: key, .. }] if *key == repository)
            );
        }

        app.status = None;
        drop(app.apply_workspace_model_update(ModelUpdate::ReopenFailed {
            reopen: previous_reopen,
            registry: Some(old.identity),
            repository: repository.clone(),
            error: "the old request was refused".into(),
        }));
        drop(app.apply_workspace_model_update(published(
            previous,
            EditReceipt {
                identity: old.identity,
                sequence: old.sequence,
                effects: EditEffects {
                    projects: vec![held_project(&repository)],
                    ..Default::default()
                },
            },
            vec![],
        )));
        assert!(app.status.is_none());
        assert_eq!(app.workspace_model.identity, successor.identity);
    }
}

#[test]
fn a_delayed_reopen_reply_cannot_settle_a_new_picker_load_before_it_publishes() {
    let (mut app, project, repository) = app_with_project();
    let mut model = registry(Vec::new());
    model.projects.push(held_project(&repository));
    drop(app.apply_workspace_model_update(connected(model.clone())));
    let requests = intercept_publishes(&mut app);
    picked_project_reopen(
        &mut app,
        project,
        &repository,
        project_close_at(model.identity, 0),
    );
    app.publish_project_opened(project);
    let old = requests.try_recv_request().unwrap();
    let old_reopen = Arc::clone(old.reopen.as_ref().unwrap());

    drop(app.project_load_task(repository.clone(), Some(project), false, None));
    let generation = app.repository_load.generations[&project];
    drop(app.update(Message::RepositoryLoaded {
        open_cards: false,
        project_id: project,
        generation,
        result: Err("the checkout was temporarily unavailable".into()),
    }));
    assert!(!app.project_ui.is_reopening(&repository));
    assert!(old_reopen.cancelled.is_cancelled());

    app.project_ui.closed.insert(repository.clone());
    let picker = ProjectId::new();
    drop(app.project_load_task(repository.clone(), Some(picker), true, None));
    drop(app.update(Message::RepositoryLocationResolved {
        project_id: picker,
        result: Ok(crate::app::repository_loaded::PickedRepository {
            checkout: repository.clone(),
            repository: repository.clone(),
            kind: ProjectKind::Git,
        }),
    }));
    assert_eq!(
        app.project_ui
            .reopening
            .get(&picker)
            .map(|target| &target.repository),
        Some(&repository)
    );
    assert!(drain(&requests).is_empty());
    app.status = None;
    drop(app.apply_workspace_model_update(ModelUpdate::ReopenFailed {
        reopen: old_reopen,
        registry: Some(model.identity),
        repository: repository.clone(),
        error: "the old request was refused".into(),
    }));
    drop(app.apply_workspace_model_update(published(
        old,
        EditReceipt {
            identity: model.identity,
            sequence: model.sequence,
            effects: EditEffects {
                projects: model.projects.clone(),
                ..Default::default()
            },
        },
        vec![],
    )));
    assert_eq!(
        app.project_ui
            .reopening
            .get(&picker)
            .map(|target| &target.repository),
        Some(&repository)
    );
    assert!(app.status.is_none());
}

#[test]
fn a_queued_reopen_waits_for_its_registry_and_cannot_outlive_cancellation() {
    let (mut app, project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    let requests = intercept_publishes(&mut app);
    let observed = project_close_at(app.workspace_model.identity, 0);
    picked_project_reopen(&mut app, project, &repository, observed);
    app.publish_project_opened(project);
    let request = requests.try_recv_request().unwrap();
    let reopen = Arc::clone(request.reopen.as_ref().unwrap());
    let mut pending = Some((request, std::time::SystemTime::now()));
    let (mut client, server) = publisher_connection(|peer, _| {
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    let (updates, received) = async_channel::unbounded();
    let (requests, incoming) = async_channel::unbounded();
    drop(requests);
    let mut obsolete = Mirror::for_model(&registry(Vec::new()));
    assert_eq!(
        publish_with_mirror(
            &updates,
            &incoming,
            &mut pending,
            &mut client,
            &mut obsolete
        ),
        Err("the publisher's connection predates this project reopen".into())
    );
    assert!(pending.is_some());

    reopen.cancelled.cancel();
    let mut current = Mirror::for_model(&app.workspace_model);
    assert!(
        publish_with_mirror(&updates, &incoming, &mut pending, &mut client, &mut current).is_err()
    );
    assert!(pending.is_none());
    assert!(received.try_recv().is_err());
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_guarded_project_reopen_sends_nothing_to_an_older_daemon() {
    let (mut client, server) = publisher_connection(|peer, _| {
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    let result = client.reopen_observed_project(
        "/project".into(),
        "Project".into(),
        crate::model::ProjectKind::Git,
        crate::workspace_model::ProjectCloseObservation {
            registry: uuid::Uuid::new_v4(),
            through: 7,
        },
    );
    assert!(matches!(
        result,
        Err(crate::control::ControlError::Remote {
            code: ProtocolErrorCode::InvalidRequest,
            retryable: false,
            ..
        }),
    ));
    drop(client);
    server.join().unwrap();
}

#[test]
fn a_project_reopen_retries_with_only_the_close_the_picker_observed() {
    let (mut app, project, repository) = app_with_project();
    let mut initial = registry(Vec::new());
    initial.sequence = 3;
    initial.closed_projects.push(repository.clone());
    assert!(app.install_workspace_model_snapshot(initial.clone()));

    // The window can read a newer receipt for another project before it
    // discovers that this project reopened and closed again.
    drop(app.apply_workspace_model_update(observed(
        &initial,
        9,
        ModelEdit::OpenProject {
            repository: "/unrelated".into(),
            name: "unrelated".into(),
            kind: ProjectKind::Git,
        },
        EditEffects {
            projects: vec![held_project(Path::new("/unrelated"))],
            ..Default::default()
        },
    )));
    assert_eq!(app.workspace_model.sequence, 9);
    let observed = app.project_close_observations()[&repository].unwrap();
    assert_eq!(observed, project_close_at(initial.identity, 3));

    let requests = intercept_publishes(&mut app);
    picked_project_reopen(&mut app, project, &repository, observed);
    app.publish_project_opened(project);
    let request = requests.try_recv_request().unwrap();
    let mut pending = Some((request, std::time::SystemTime::now()));
    let (updates, received) = async_channel::unbounded();
    let (queue, incoming) = async_channel::unbounded();
    drop(queue);
    let mut mirror = Mirror::for_model(&app.workspace_model);
    for reply in [false, true] {
        let repository = repository.clone();
        let (mut client, server) =
            super::test_server::named_project_publisher(move |peer, proof| {
                let (id, request) = super::test_server::read_observed_project_reopen(peer, proof);
                assert_eq!(request.repository, repository);
                assert_eq!(request.observed, observed);
                if reply {
                    publisher_reply(
                        peer,
                        proof,
                        id,
                        ServerMessage::Error(ProtocolError::new(
                            ProtocolErrorCode::InvalidRequest,
                            "The project closed again. Open it again.",
                            false,
                        )),
                    );
                }
            });
        assert!(
            publish_with_mirror(&updates, &incoming, &mut pending, &mut client, &mut mirror)
                .is_err()
        );
        drop(client);
        server.join().unwrap();
        assert_eq!(pending.is_some(), !reply);
    }
    let refusal = received.try_recv().unwrap();
    assert!(
        matches!(&refusal, ModelUpdate::ReopenFailed { repository: key, .. } if key == &repository)
    );
    drop(app.apply_workspace_model_update(refusal));
    assert!(app.workspace_model.closed_projects.contains(&repository));
    assert!(!app.project_ui.is_reopening(&repository));
}

/// Replaces the publish queue with one the test can read, which is how the
/// window's side of a publish is observed without a daemon.
fn intercept_publishes(app: &mut Cagents) -> TestModelRequests {
    let (tx, rx) = test_model_channel();
    app.workspace_model_tx = tx;
    rx
}

fn drain(rx: &TestModelRequests) -> Vec<ModelEdit> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// A real checkout, because adopting a project runs the repository loader
/// for real: what is being asserted is what that load does to this window.
///
/// `None` when there is no usable `git`, so the suite skips rather than
/// failing on a machine without one.
fn git_checkout() -> Option<tempfile::TempDir> {
    let checkout = tempfile::tempdir().expect("temporary directory");
    let initialized = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(checkout.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    initialized
        .is_ok_and(|status| status.success())
        .then_some(checkout)
}

/// Runs a task to its first window message.
///
/// The repository load is the whole subject here - the window does nothing
/// observable until it finishes - so the test drives it rather than
/// synthesising the message it produces, which is the one thing that would
/// hide the flag under test. The start page follows an update with messages of
/// its own, which are not the answer to it.
fn first_message(task: Task<Message>) -> Option<Message> {
    first_matching_message(task, |message| !matches!(message, Message::Start(_)))
}

pub(in crate::app) fn first_matching_message(
    task: Task<Message>,
    mut matches: impl FnMut(&Message) -> bool,
) -> Option<Message> {
    use cosmic::iced::futures::StreamExt;

    let mut stream = cosmic::iced::runtime::task::into_stream(task)?;
    // A tokio runtime rather than a bare executor: the loader runs on
    // `spawn_blocking`, which panics outside one.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
        .block_on(async move {
            while let Some(action) = stream.next().await {
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                    && matches(&message)
                {
                    return Some(message);
                }
            }
            None
        })
}

#[test]
fn shared_folder_reopen_loads_new_rows_and_keeps_an_adopted_terminal_in_its_folders_channel() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::workspace_model::views::{Change, Scope, View};

    fn sidebar_frame(
        app: &Cagents,
        renderer: &mut cosmic::Renderer,
        cache: cosmic::iced::runtime::user_interface::Cache,
    ) -> (
        cosmic::iced::runtime::user_interface::Cache,
        Vec<(String, [f64; 4])>,
    ) {
        use cosmic::iced::{
            Size,
            advanced::{clipboard, mouse},
        };
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let mut ui = cosmic::iced::runtime::UserInterface::build(
            crate::sidebar::view_in_window(
                &app.sidebar_model,
                &app.sidebar_state,
                crate::sidebar::SidebarMode::Expanded,
                280.0,
                false,
                &shortcuts,
                crate::sidebar::WindowCorner::default(),
            ),
            Size::new(280.0, 900.0),
            cache,
            renderer,
        );
        let mut messages = Vec::new();
        ui.update(
            &[],
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(messages.is_empty());
        ui.draw(
            renderer,
            &cosmic::theme::active(),
            &cosmic::iced::advanced::renderer::Style::default(),
            mouse::Cursor::Unavailable,
        );
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let rows = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| {
                let label = node.node().label()?;
                let bounds = node.node().bounds()?;
                (node.node().role() == iced_accessibility::accesskit::Role::Button
                    && !node.node().is_hidden()
                    && !node.node().is_disabled()
                    && (label.starts_with("Project ") || label.starts_with("Open channel ")))
                .then(|| {
                    (
                        label.to_owned(),
                        [bounds.x0, bounds.y0, bounds.x1, bounds.y1],
                    )
                })
            })
            .collect();
        (ui.into_cache(), rows)
    }

    fn reopen(app: &mut Cagents, path: &Path, sequence: u64) {
        let name = path.file_name().unwrap().to_string_lossy();
        let update = observed_project(
            &app.workspace_model,
            sequence,
            path,
            &name,
            ProjectKind::Folder,
            true,
        );
        let task = app.update(Message::WorkspaceModelObserved(Box::new(update)));
        let loaded = first_message(task).expect("the actual model edit schedules its loader");
        assert!(matches!(&loaded, Message::RepositoryLoaded {
            open_cards: false,
            result: Ok(loaded),
            ..
        } if loaded.project.repository == path && loaded.project.kind == ProjectKind::Folder));
        drop(app.update(loaded));
        // The background loader queues this reconciliation before the
        // publisher can offer the freshly discovered worktree scope.
        drop(app.update(Message::RepositoryReconciliationDue));
    }

    let mut renderer = super::super::tests::headless_renderer();
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let parent = root.join("parent");
    let nested = parent.join("nested");
    let control = root.join("control");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&control).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(true);
    let control_card = app.workspace.focused().unwrap();
    let CardKind::Terminal(mut session) = app.card_state(control_card).unwrap().kind.clone() else {
        panic!("the original control pane is a terminal")
    };
    if let CardKind::Terminal(control_session) = &mut app.card_state_mut(control_card).unwrap().kind
    {
        control_session.launch.working_directory = control.clone();
    }
    drop(app.select_worktree(control.clone(), false));
    app.refresh_ui.focused = false;
    let focused = app.workspace.focused();
    let strip = app.workspace.order().collect::<Vec<_>>();
    let published = intercept_publishes(&mut app);
    drop(
        app.update(Message::WorkspaceModelObserved(Box::new(connected(
            registry(Vec::new()),
        )))),
    );
    reopen(&mut app, &parent, 1);
    assert!(app.known_worktree_roots.contains(&parent));
    assert_eq!(app.worktree_scope_for(&nested), Some(parent.clone()));
    let parent_key = app.sidebar_model.worktree_at(&parent).unwrap();
    let scope = app.worktree_view_scope(&parent).unwrap();
    assert!(matches!(&scope, Scope::Worktree { path, .. } if *path == parent));

    // A real seed acknowledgment precedes the newly observed session.
    // Unlike the old NO_REGISTRY fixture, subsequent publication and
    // canonical projection therefore both run through the App reducer.
    let mut model = app.workspace_model.clone();
    model.sequence = 2;
    let mut view = View::empty(scope.clone());
    view.revision = 1;
    model.views.push(view);
    let seed = std::iter::from_fn(|| published.try_recv_request().ok())
        .find(|request| matches!(&request.edit, ModelEdit::SeedView { scope: seeded, .. } if *seeded == scope))
        .expect("the new folder offers its scope");
    let update = seed_receipt(&app, seed, &model);
    drop(app.update(Message::WorkspaceModelObserved(Box::new(update))));
    drain(&published);
    session.id = TerminalId::new();
    session.launch.working_directory = nested.clone();
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("shared-folder-test"),
        boot_id: crate::model::BootId::new("shared-folder-test"),
        host_incarnation: crate::model::HostIncarnation::new("shared-folder-test"),
    };
    let terminal = session.id;
    let mut descriptor = crate::terminal::ipc::TerminalDescriptor::relaunchable(
        terminal,
        session.launch.clone(),
        None,
    );
    descriptor.session = session.clone();
    assert!(!app.durable.cards.iter().any(|card| {
        matches!(&card.kind, CardKind::Terminal(current) if current.id == terminal)
    }));
    drop(app.update(Message::HostedTerminalsObserved(vec![descriptor])));
    let cards = app
        .durable
        .cards
        .iter()
        .filter(|card| matches!(&card.kind, CardKind::Terminal(current) if current.id == terminal))
        .map(|card| card.id)
        .collect::<Vec<_>>();
    assert_eq!(cards.len(), 1);
    let card = cards[0];
    assert!(
        !app.durable.card_scopes.contains_key(&card),
        "an owning Folder's filing stays derived"
    );
    assert_eq!(
        app.card_worktree(app.card_state(card).unwrap()),
        Some(parent.as_path()),
        "adoption files the pane under the Folder that owns it, not the active control"
    );
    let working = Activity::new(Provider::Omp, ActivityState::Working);
    app.sidebar_state.set_agent_activity(
        card,
        parent_key.project_id,
        parent_key.worktree_id,
        working,
    );
    app.sidebar_state
        .observe_agent_update(card, parent_key.project_id, parent_key.worktree_id);
    app.publish_view_changes();
    // Every window adopts the terminal itself, so none publishes it (#5832).
    assert!(
        !drain(&published).into_iter().any(|edit| matches!(
            edit,
            ModelEdit::ChangeView {
                change: Change::Insert { pane, .. },
                ..
            } if pane.id == card
        )),
        "an adopted pane stays in this window"
    );
    let (retained_cache, before_rows) = sidebar_frame(
        &app,
        &mut renderer,
        cosmic::iced::runtime::user_interface::Cache::default(),
    );
    assert!(
        before_rows
            .iter()
            .any(|(label, _)| label == "Project parent, 1 agent working, 1 unread chat"),
        "{before_rows:?}"
    );
    assert!(
        !before_rows
            .iter()
            .any(|(label, _)| label == "Project nested")
    );
    // The window asks which channel takes the pane, before a nested Folder
    // can claim its directory. This daemon names none, so it makes one.
    app.channel_ui.strip_adoption_pending = true;
    app.adopt_strip_cards();
    let asked = drain(&published)
        .into_iter()
        .find_map(|edit| match edit {
            ModelEdit::CreateChannel { id, .. } => Some(id),
            _ => None,
        })
        .expect("the window asks for the pane's channel");
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::StripChannelAnswered {
            request: asked,
            channel: None,
        },
    ))));
    reopen(&mut app, &nested, 4);
    let nested_key = app
        .sidebar_model
        .worktree_at(&nested)
        .expect("the model-driven nested Folder must have its own row");
    assert_ne!(nested_key.project_id, parent_key.project_id);
    assert_eq!(
        app.sidebar_model
            .projects
            .iter()
            .filter(|project| project.repository == parent)
            .count(),
        1
    );
    assert_eq!(
        app.sidebar_model
            .projects
            .iter()
            .filter(|project| project.repository == nested)
            .count(),
        1
    );
    let (_, after_rows) = sidebar_frame(&app, &mut renderer, retained_cache);
    for expected in ["Project parent", "Project nested"] {
        let matches = after_rows
            .iter()
            .filter(|(label, _)| label == expected)
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "the retained real sidebar must expose {expected}"
        );
        let bounds = matches[0].1;
        assert!(
            bounds[0] >= 0.0
                && bounds[1] >= 0.0
                && bounds[2] > bounds[0]
                && bounds[3] > bounds[1]
                && bounds[2] <= 280.0
                && bounds[3] <= 900.0
        );
    }
    // The parent's strip held the pane only here, so it joins the parent
    // checkout's channel, as #3835 moves every such pane.
    assert!(
        app.durable.channels.iter().any(|channel| {
            channel.project_id == parent_key.project_id && channel.cards.contains(&card)
        }),
        "the pane joins its own Folder's channel, not the nested Folder's"
    );
    assert!(
        after_rows
            .iter()
            .any(|(label, _)| label.starts_with("Open channel New channel,")
                && label.contains("working")),
        "the agent's activity follows it to that channel's row: {after_rows:?}"
    );
    assert_eq!(
        app.sidebar_state
            .agent_activity(nested_key.project_id, nested_key.worktree_id),
        None
    );
    assert!(
        !app.sidebar_state
            .has_agent_update(nested_key.project_id, nested_key.worktree_id)
    );
    assert!(!app.durable.card_scopes.contains_key(&card));
    assert_eq!(app.active_workspace.as_ref(), Some(&control));
    assert_eq!(app.workspace.focused(), focused);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), strip);
    assert!(
        matches!(&app.card_state(card).unwrap().kind, CardKind::Terminal(current) if *current == session)
    );
}

/// A project this window has never seen - opened from a shell with
/// `cagents project open`, or in another window - arrives as a sidebar row
/// and nothing else.
///
/// Adoption used to read the repository the way a user opening one in this
/// window does, which selects its worktree and starts a terminal in it. In
/// every window at once: the user's active worktree was replaced under
/// them by a repository someone else named, and a terminal they never
/// started appeared in it. A project the registry names is news, not an
/// instruction.
#[test]
fn a_fresh_window_adopts_the_shared_folder_kind_without_git_rediscovery() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    std::fs::create_dir(repository.join(".git")).unwrap();
    std::fs::write(repository.join(".git/HEAD"), "invalid ref\n").unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.workspace_model = WorkspaceModel {
        projects: vec![ModelProject {
            repository: repository.clone(),
            name: "Folder".into(),
            kind: ProjectKind::Folder,
            ordinal: 1,
        }],
        ..registry(Vec::new())
    }
    .into();
    let message = first_message(app.reconcile_workspace_model()).unwrap();
    drop(app.update(message));
    let project = app.sidebar_model.projects.first().unwrap();
    assert_eq!(project.repository, repository);
    assert_eq!(project.kind, ProjectKind::Folder);
    assert!(project.worktrees.is_empty());
    assert!(app.durable.cards.is_empty());
}

/// Another window noticed the repository first. This one's row keeps its
/// channels and becomes a Git project with its own next read.
#[test]
fn a_folder_another_window_found_a_repository_in_keeps_its_row_here() {
    let Some(checkout) = git_checkout() else {
        return;
    };
    let repository = checkout.path().canonicalize().unwrap();
    let project = ProjectId::new();
    let channel = ChannelId::new();
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.sidebar_model.projects.push(
        SidebarProject::new(
            project,
            RepositoryId(project.as_uuid()),
            "Notes".into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    let mut held = local(channel, project, "Plan", 1);
    held.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(held);
    let folder = ModelProject {
        repository: repository.clone(),
        name: "Notes".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    };
    let mut model = registry(vec![shared(channel, &repository, "Plan", 1)]);
    model.projects.push(folder);
    app.workspace_model = model.clone().into();

    model.sequence += 1;
    model.projects[0].kind = ProjectKind::Git;
    let task = app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model),
    )));
    drop(task);
    assert_eq!(app.sidebar_model.projects.len(), 1);
    let task = app.begin_repository_load(repository.clone(), project, false, None);
    let loaded = first_matching_message(task, |message| {
        matches!(message, Message::RepositoryLoaded { .. })
    })
    .expect("the row reads its repository");
    drop(app.update(loaded));

    assert_eq!(app.sidebar_model.projects.len(), 1);
    let row = app.sidebar_model.project(project).unwrap();
    assert_eq!(row.kind, ProjectKind::Git);
    assert_eq!(row.repository, repository);
    assert_eq!(row.worktrees.len(), 1);
    assert_eq!(app.durable.channels.len(), 1);
    assert_eq!(app.durable.channels[0].id, channel);
    assert_eq!(app.durable.channels[0].project_id, project);
}

#[test]
fn a_shared_folder_is_adopted_on_focus_regain_after_its_path_appears() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap().join("later");
    let mut app = super::super::tests::context_inspector_test_app(false);
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))));
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        repository: repository.clone(),
        name: "later".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    });
    let channel = ChannelId::new();
    model
        .channels
        .push(shared(channel, &repository, "Shared", 1));

    let attempt = app.update(Message::WorkspaceModelObserved(Box::new(connected(
        model.clone(),
    ))));
    let sequence = app.repository_load.sequence;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model.clone()),
    ))));
    assert_eq!(
        app.repository_load.sequence, sequence,
        "only one read owns the path"
    );
    let failed = first_message(attempt).expect("the worker checks the missing path");
    assert!(matches!(
        &failed,
        Message::RepositoryLoaded { result: Err(_), .. }
    ));
    let notices = app.notices.entries.len();
    app.sidebar_model.data_state = SidebarDataState::Error("An earlier picker read failed".into());
    drop(app.update(failed));
    assert_eq!(
        app.repository_load.sequence, sequence,
        "completion waits for refresh"
    );
    assert!(app.sidebar_model.projects.is_empty());
    let unavailable = &app.sidebar_model.unavailable_projects[0];
    assert_eq!(app.sidebar_model.data_state, SidebarDataState::Ready);
    assert_eq!(unavailable.repository, repository);
    assert_eq!(
        unavailable.reason,
        format!(
            "{} isn't there. If it's on another drive, connect the drive, then try again.",
            repository.display()
        )
    );
    assert!(app.durable.channels.is_empty());
    assert_ne!(
        app.refresh_subscription().units(),
        0,
        "the failed checkout arms the refresh wake even without an available project"
    );
    assert_eq!(
        app.notices.entries.len(),
        notices,
        "passive adoption stays quiet"
    );

    std::fs::create_dir(&repository).unwrap();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model.clone()),
    ))));
    assert_eq!(
        app.repository_load.sequence, sequence,
        "unchanged model reads respect backoff"
    );
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, false))));
    let loaded = first_matching_message(
        app.update(Message::RefreshUi(refresh_ui::Action::Focused(main, true))),
        |message| matches!(message, Message::RepositoryLoaded { .. }),
    )
    .expect("returning focus retries the shared checkout before its backoff elapses");
    assert!(matches!(
        &loaded,
        Message::RepositoryLoaded { result: Ok(_), .. }
    ));
    drop(app.update(loaded));
    drop(app.update(Message::RepositoryReconciliationDue));
    let project = app.sidebar_model.projects.first().unwrap();
    assert_eq!(project.repository, repository);
    assert_eq!(project.kind, ProjectKind::Folder);
    assert!(app.sidebar_model.unavailable_projects.is_empty());
    assert_eq!(app.durable.channels[0].id, channel);
    assert_eq!(app.durable.channels[0].project_id, project.id);
    assert!(app.durable.cards.is_empty());
    let sequence = app.repository_load.sequence;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model),
    ))));
    assert_eq!(
        app.repository_load.sequence, sequence,
        "an installed project needs no second read"
    );
    assert_eq!(app.sidebar_model.projects.len(), 1);
}

#[test]
fn a_shared_git_project_retries_on_a_refresh_tick_without_losing_focus() {
    let Some(checkout) = git_checkout() else {
        eprintln!("skipping: `git` is not available on PATH");
        return;
    };
    let repository = checkout.path().join(".git").canonicalize().unwrap();
    let head = repository.join("HEAD");
    let saved_head = repository.join("HEAD.saved");
    std::fs::rename(&head, &saved_head).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        repository: repository.clone(),
        name: "Git project".into(),
        kind: ProjectKind::Git,
        ordinal: 1,
    });

    let failed =
        first_message(app.update(Message::WorkspaceModelObserved(Box::new(connected(model)))))
            .expect("the worker tries the existing directory");
    let Message::RepositoryLoaded {
        project_id: failed_id,
        result: Err(_),
        ..
    } = &failed
    else {
        panic!("Git discovery must fail while HEAD is missing");
    };
    let failed_id = *failed_id;
    drop(app.update(failed));
    assert!(app.sidebar_model.projects.is_empty());
    assert_eq!(
        app.sidebar_model.unavailable_projects[0].reason,
        format!(
            "Git couldn't read the project at {}. Run git status there in a terminal to see why.",
            checkout.path().canonicalize().unwrap().display()
        )
    );
    assert!(!app.repository_load.generations.contains_key(&failed_id));
    assert!(
        !app.repository_load
            .github_availability
            .contains_key(&failed_id)
    );
    assert!(app.shared_project_recovery.retry_deadline().is_some());

    std::fs::rename(&saved_head, &head).unwrap();
    app.refresh_ui.focused = true;
    app.shared_project_recovery.make_retry_due(&repository);
    let loaded = first_message(app.update(Message::RefreshUi(refresh_ui::Action::Tick)))
        .expect("the refresh tick retries after Git discovery failed");
    assert!(
        matches!(&loaded, Message::RepositoryLoaded { result: Ok(loaded), .. }
        if matches!(loaded.github, GitHubAvailability::Loading { confirmed: None }))
    );
    drop(app.update(loaded));
    assert_eq!(app.sidebar_model.projects.len(), 1);
    assert_eq!(app.sidebar_model.projects[0].repository, repository);
    assert_eq!(app.sidebar_model.projects[0].kind, ProjectKind::Git);
}

#[test]
fn a_model_project_change_resets_only_its_own_backoff() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        repository: root.join("first"),
        name: "First".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    });
    let failed = first_message(
        app.update(Message::WorkspaceModelObserved(Box::new(connected(
            model.clone(),
        )))),
    )
    .unwrap();
    drop(app.update(failed));
    model.sequence += 1;
    model.projects.push(ModelProject {
        repository: root.join("second"),
        name: "Second".into(),
        kind: ProjectKind::Folder,
        ordinal: 2,
    });
    let failed = first_message(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model.clone()),
    ))))
    .unwrap();
    drop(app.update(failed));
    assert_eq!(app.sidebar_model.unavailable_projects.len(), 2);

    let sequence = app.repository_load.sequence;
    model.sequence += 1;
    model.projects[0].ordinal = 3;
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model.clone()),
    ))));
    assert_eq!(
        app.repository_load.sequence, sequence,
        "a reorder elsewhere keeps the backoff"
    );

    std::fs::create_dir(&model.projects[1].repository).unwrap();
    model.sequence += 1;
    model.projects[1].name = "Renamed second".into();
    let loaded = first_message(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model.clone()),
    ))))
    .unwrap();
    assert_eq!(app.repository_load.sequence, sequence + 1);
    drop(app.update(loaded));
    assert!(
        app.project_for_repository(&model.projects[1].repository)
            .is_some()
    );
    assert_eq!(app.sidebar_model.unavailable_projects.len(), 1);
    assert_eq!(
        app.sidebar_model.unavailable_projects[0].repository,
        model.projects[0].repository
    );
}

/// Every window message a task produces that `matches`, in order.
fn matching_messages(
    task: Task<Message>,
    mut matches: impl FnMut(&Message) -> bool,
) -> Vec<Message> {
    use cosmic::iced::futures::StreamExt;

    let Some(mut stream) = cosmic::iced::runtime::task::into_stream(task) else {
        return Vec::new();
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
        .block_on(async move {
            let mut messages = Vec::new();
            while let Some(action) = stream.next().await {
                if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                    && matches(&message)
                {
                    messages.push(message);
                }
            }
            messages
        })
}

/// The unavailable row's Try again reads the checkout at once, whatever its
/// backoff, says so while it does, and the project it loads lands where the
/// row stood (#6523).
#[test]
fn an_unavailable_shared_projects_try_again_reads_it_now_and_keeps_its_place() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let docs = root.join("docs");
    let web = root.join("web");
    std::fs::create_dir(&web).unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut model = registry(Vec::new());
    for (ordinal, (repository, name)) in [(&docs, "docs"), (&web, "web")].into_iter().enumerate() {
        model.projects.push(ModelProject {
            repository: repository.clone(),
            name: name.into(),
            kind: ProjectKind::Folder,
            ordinal: ordinal as u32 + 1,
        });
    }
    let loads = matching_messages(
        app.update(Message::WorkspaceModelObserved(Box::new(connected(model)))),
        |message| matches!(message, Message::RepositoryLoaded { .. }),
    );
    assert_eq!(loads.len(), 2);
    for loaded in loads {
        drop(app.update(loaded));
    }
    let listed = |app: &Cagents| {
        app.sidebar_model
            .projects
            .iter()
            .map(|project| project.repository.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&app), [web.clone()]);
    assert_eq!(app.sidebar_model.unavailable_projects[0].repository, docs);
    assert!(!app.sidebar_model.unavailable_projects[0].reloading);

    std::fs::create_dir(&docs).unwrap();
    let sequence = app.repository_load.sequence;
    let retry = app.update(Message::Sidebar(SidebarAction::RetryUnavailableProject(
        docs.clone(),
    )));
    assert_eq!(
        app.repository_load.sequence,
        sequence + 1,
        "Try again does not wait for the backoff"
    );
    assert!(app.sidebar_model.unavailable_projects[0].reloading);
    drop(
        app.update(Message::Sidebar(SidebarAction::RetryUnavailableProject(
            docs.clone(),
        ))),
    );
    assert_eq!(
        app.repository_load.sequence,
        sequence + 1,
        "a read in flight is not started twice"
    );
    let loaded = first_message(retry).expect("Try again reads the checkout");
    assert!(matches!(
        &loaded,
        Message::RepositoryLoaded { result: Ok(_), .. }
    ));
    drop(app.update(loaded));
    assert!(app.sidebar_model.unavailable_projects.is_empty());
    assert_eq!(listed(&app), [docs, web], "by path, where the row stood");
}

#[test]
fn closing_and_reopening_a_shared_project_fences_its_in_flight_adoption() {
    let directory = tempfile::tempdir().unwrap();
    let repository = directory.path().canonicalize().unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    let mut model = registry(Vec::new());
    model.sequence = 1;
    model.projects.push(ModelProject {
        repository: repository.clone(),
        name: "Shared folder".into(),
        kind: ProjectKind::Folder,
        ordinal: 1,
    });
    let old = first_message(
        app.update(Message::WorkspaceModelObserved(Box::new(connected(
            model.clone(),
        )))),
    )
    .expect("the original load completes but its message remains queued");
    let Message::RepositoryLoaded {
        project_id,
        result: Ok(_),
        ..
    } = &old
    else {
        panic!("the fixture checkout must load");
    };
    let old_id = *project_id;
    model.sequence = 2;
    model.projects.clear();
    model.closed_projects.push(repository.clone());
    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Read(model),
    ))));
    assert!(app.project_ui.closed.contains(&repository));
    assert!(!app.repository_load.generations.contains_key(&old_id));
    assert!(app.shared_project_recovery.retry_deadline().is_none());

    let reopen = observed_project(
        &app.workspace_model,
        3,
        &repository,
        "Shared folder",
        ProjectKind::Folder,
        true,
    );
    let new = app.update(Message::WorkspaceModelObserved(Box::new(reopen)));
    assert!(!app.project_ui.closed.contains(&repository));
    drop(app.update(old));
    assert!(app.sidebar_model.projects.is_empty());
    assert!(app.sidebar_model.unavailable_projects.is_empty());
    let loaded = first_message(new).expect("reopening starts a new load");
    drop(app.update(loaded));
    assert_ne!(app.project_for_repository(&repository), Some(old_id));
    assert_eq!(app.sidebar_model.projects.len(), 1);
}

#[test]
fn an_adopted_project_is_a_sidebar_row_and_takes_neither_a_card_nor_the_place() {
    let Some(checkout) = git_checkout() else {
        eprintln!("skipping: `git` is not available on PATH");
        return;
    };
    let (mut app, _, _) = app_with_project();
    let cards = app.durable.cards.len();
    let focused = app.workspace.focused();
    // The key the CLI and a window both derive: the common Git directory.
    let repository = checkout
        .path()
        .join(".git")
        .canonicalize()
        .expect("an absolute key");
    app.workspace_model = WorkspaceModel {
        projects: vec![ModelProject {
            kind: Default::default(),
            repository: repository.clone(),
            name: "opened elsewhere".into(),
            ordinal: 1,
        }],
        ..registry(Vec::new())
    }
    .into();

    let loaded = first_message(app.reconcile_workspace_model())
        .expect("adopting a project reads the repository it names");
    let _ = app.update(loaded);

    assert!(
        app.sidebar_model
            .projects
            .iter()
            .any(|project| project.repository == repository),
        "the adopted project is in this window's sidebar"
    );
    assert_eq!(
        app.durable.cards.len(),
        cards,
        "adoption starts no terminal, so no card appears"
    );
    assert_eq!(
        app.active_workspace, None,
        "and it does not move the user into the repository it just heard about"
    );
    assert_eq!(app.workspace.focused(), focused);
}

/// A channel another window created arrives as a scope, not as a
/// conversation: N windows adopting one channel must not start N chats in
/// it, and the cards inside a channel are each window's own business.
///
/// It also has to reach the sidebar. The key the channel carries is the
/// project's common Git directory, and when the CLI keyed it on the work
/// tree instead, adoption found no owner and retained the channel forever:
/// the model held it, the store never did, and no window showed it.
#[test]
fn an_adopted_channel_arrives_empty_and_starts_no_conversation() {
    let (mut app, project, repository) = app_with_project();
    let cards = app.durable.cards.len();
    let id = ChannelId::new();
    app.workspace_model = registry(vec![shared(id, &repository, "created elsewhere", 7)]).into();

    let _ = app.reconcile_workspace_model();

    let adopted = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .expect("the channel is adopted into this window");
    assert_eq!(adopted.project_id, project);
    assert_eq!(adopted.title, "created elsewhere");
    assert_eq!(adopted.ordinal, 7);
    assert!(
        adopted.cards.is_empty(),
        "an adopted channel holds no cards"
    );
    assert_eq!(adopted.focused, None);
    assert_eq!(
        app.durable.cards.len(),
        cards,
        "adoption starts no conversation, so no card appears"
    );
    app.refresh_sidebar_channels();
    let rows =
        crate::sidebar::channels_in_display_order(app.sidebar_model.projects[0].channels.iter());
    assert_eq!(
        rows.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![id],
        "an adopted channel is a row, not just a record"
    );
}

/// A channel's checkout is part of what it is, so every window shows it
/// working in the same directory: one made here tells the registry, and one
/// the registry holds arrives with it.
#[test]
fn a_channels_checkout_is_published_and_adopted() {
    let (mut app, project, repository) = app_with_project();
    let published = intercept_publishes(&mut app);
    let feature = PathBuf::from("/repo-feature");
    let mine = app
        .create_channel(
            project,
            "feature".into(),
            Default::default(),
            Some(feature.clone()),
        )
        .unwrap();
    assert!(drain(&published).iter().any(|edit| matches!(
        edit,
        ModelEdit::CreateChannel { id, checkout: Some(checkout), .. }
            if *id == mine && *checkout == feature
    )));

    let theirs = ChannelId::new();
    let mut elsewhere = shared(theirs, &repository, "created elsewhere", 7);
    elsewhere.checkout = Some(feature.clone());
    app.workspace_model = registry(vec![elsewhere]).into();
    let _ = app.reconcile_workspace_model();
    let adopted = |app: &Cagents| {
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == theirs)
            .expect("the channel is adopted into this window")
            .checkout
            .clone()
    };
    assert_eq!(adopted(&app), Some(feature));

    app.workspace_model.channels[0].checkout = None;
    app.workspace_model.sequence += 1;
    let _ = app.reconcile_workspace_model();
    assert_eq!(adopted(&app), None, "the registry's checkout wins");
}

/// The registry's rank decides the order, so an adopted channel created
/// after a local one renders above it - in every window, whichever one made
/// which.
#[test]
fn a_newer_adopted_channel_renders_above_an_older_local_one() {
    let (mut app, project, repository) = app_with_project();
    let mine = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(local(mine, project, "mine", 3));
    let adopted = ChannelId::new();
    app.workspace_model = registry(vec![
        shared(mine, &repository, "mine", 3),
        shared(adopted, &repository, "theirs", 9),
    ])
    .into();

    let _ = app.reconcile_workspace_model();
    app.refresh_sidebar_channels();

    let rows =
        crate::sidebar::channels_in_display_order(app.sidebar_model.projects[0].channels.iter());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, adopted, "the newer channel is on top");
    assert_eq!(rows[1].id, mine);
}

/// A channel deleted anywhere disappears everywhere, and its cards are
/// detached locally after the initiating client has retired host work.
#[test]
fn a_deleted_channel_detaches_its_cards_without_a_second_host_close() {
    let (mut app, project, repository) = app_with_project();
    let id = ChannelId::new();
    let conversation = app.durable.cards[0].id;
    let mut channel = local(id, project, "doomed", 4);
    channel.cards = vec![conversation];
    channel.focused = Some(conversation);
    Arc::make_mut(&mut app.durable).channels.push(channel);
    app.workspace_model = registry(vec![shared(id, &repository, "doomed", 4)]).into();
    let published = intercept_publishes(&mut app);

    let update = observed(
        &app.workspace_model,
        5,
        ModelEdit::DeleteChannel { id },
        EditEffects {
            removed_channels: vec![id],
            closed: vec![conversation],
            ..Default::default()
        },
    );
    drop(app.apply_workspace_model_update(update));
    assert!(app.channel_ui.was_deleted(id));
    assert!(!app.channel_ui.is_deleting(id));
    assert!(
        !drain(&published).iter().any(
            |edit| matches!(edit, ModelEdit::CreateChannel { id: revived, .. } if *revived == id)
        ),
        "an in-flight deletion must not resurrect an unacknowledged channel"
    );

    assert!(
        !app.durable.channels.iter().any(|channel| channel.id == id),
        "the channel is gone from this window too"
    );
    let card = app
        .durable
        .cards
        .iter()
        .find(|card| card.id == conversation)
        .expect("the card is tombstoned rather than forgotten");
    assert!(
        !card.existence.is_open(),
        "a chat that lived only in the channel goes with it"
    );
}

/// A window is not sent the echo of its own deletion, so its cached model
/// still names the channel afterwards, and the next reconciliation - any
/// other window's edit, a repository finishing loading, or a read taken
/// before the registry applied the deletion - adopted it straight back as
/// an empty channel.
#[test]
fn a_channel_this_window_deleted_is_never_adopted_back() {
    let (mut app, project, repository) = app_with_project();
    let id = ChannelId::new();
    let mut channel = local(id, project, "doomed", 4);
    channel.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let model = registry(vec![shared(id, &repository, "doomed", 4)]);
    app.workspace_model = model.clone().into();
    let published = intercept_publishes(&mut app);

    let _ = app.delete_channel(id);
    assert!(
        drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::DeleteChannel { id: deleted } if *deleted == id))
    );
    let deleted = test_server::channel_deleted(&app.workspace_model, id);
    let _ = app.apply_workspace_model_update(deleted);
    assert!(!app.durable.channels.iter().any(|channel| channel.id == id));
    drain(&published);

    let _ = app.reconcile_workspace_model();
    let _ = app.apply_workspace_model_update(ModelUpdate::Read(model));
    assert!(
        !app.durable.channels.iter().any(|channel| channel.id == id),
        "a model that predates the deletion does not revive the channel"
    );
    assert!(drain(&published).is_empty());
}

fn held_project(repository: &Path) -> ModelProject {
    ModelProject {
        repository: repository.to_path_buf(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 1,
    }
}

/// Every repository load publishes the project it opened. Restoring a
/// workspace loads every project, and the registry already holds each
/// one exactly: none of those edits may be sent, since each would commit
/// nothing and return a receipt to project.
#[test]
fn opening_a_project_the_registry_holds_identically_publishes_nothing() {
    let (mut app, project, repository) = app_with_project();
    app.sidebar_model.projects[0] = app.sidebar_model.projects[0]
        .clone()
        .with_kind(ProjectKind::Git);
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(held_project(&repository));
    let published = intercept_publishes(&mut app);

    app.publish_project_opened(project);
    assert!(drain(&published).is_empty());

    // A different name is news, and so is a project the registry lacks,
    // tombstoned, or not yet connected.
    app.workspace_model.projects[0].name = "renamed elsewhere".into();
    app.publish_project_opened(project);
    app.workspace_model.projects.clear();
    app.workspace_model.closed_projects.push(repository.clone());
    app.publish_project_opened(project);
    app.workspace_model = WorkspaceModel::default().into();
    app.publish_project_opened(project);
    let open = ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
    };
    assert_eq!(drain(&published), vec![open.clone(), open.clone(), open]);

    // An explicit reopen is always the user's intent, never redundant.
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(held_project(&repository));
    let observed = project_close_at(app.workspace_model.identity, 0);
    picked_project_reopen(&mut app, project, &repository, observed);
    app.publish_project_opened(project);
    assert!(matches!(
        drain(&published).as_slice(),
        [ModelEdit::ReopenProject { .. }]
    ));
}

/// The registry answers an `OpenProject` of a project it holds with the
/// row it already had. That receipt changes nothing this window projects,
/// so it must neither reconcile the workspace nor save it.
#[test]
fn a_receipt_confirming_a_held_project_neither_reconciles_nor_projects() {
    let (mut app, _project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.sequence = 7;
    app.workspace_model.projects.push(held_project(&repository));
    let identity = app.workspace_model.identity;
    let held = app.workspace_model.clone();
    let edit = ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
    };
    let receipt = |project: ModelProject| ModelUpdate::Committed {
        receipt: EditReceipt {
            identity,
            sequence: 7,
            effects: EditEffects {
                projects: vec![project],
                ..Default::default()
            },
        },
        edit: edit.clone(),
        views: ViewChanges::default(),
    };
    // Discovery is not primed, so a save would build a topology.
    app.shared_views.topology_build_count.set(0);
    app.shared_views.structural_pass_count.set(0);

    let (_, projection) =
        app.apply_workspace_model_update_projection(receipt(held_project(&repository)));

    assert_eq!(projection, Projection::Unchanged);
    // Through the window's update too, where the projection oracle checks
    // that skipping the projection left nothing stale.
    drop(app.update(Message::WorkspaceModelObserved(Box::new(receipt(
        held_project(&repository),
    )))));
    assert_eq!(app.shared_views.structural_pass_count.get(), 0);
    assert_eq!(app.shared_views.topology_build_count.get(), 0);
    assert_eq!(app.workspace_model, held);
    assert_eq!(
        app.shared_views.metadata_revisions[&MetadataKey::Project(repository.clone())],
        7,
        "the confirmed row still fences older metadata"
    );

    // A receipt that renames the project is a change, reconciled as before.
    let mut renamed = held_project(&repository);
    renamed.name = "renamed".into();
    let (_, projection) = app.apply_workspace_model_update_projection(receipt(renamed));
    assert_eq!(projection, Projection::Full);
    assert_eq!(app.shared_views.structural_pass_count.get(), 1);
    assert_eq!(app.workspace_model.projects[0].name, "renamed");
}

/// Background repository loads that finish together reconcile together;
/// any other message reconciles them first, so no other handler sees a
/// loaded repository unreconciled.
#[test]
fn a_deferred_repository_reconciliation_runs_before_any_other_message() {
    let (mut app, _project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(held_project(&repository));
    drop(app.defer_repository_reconciliation(repository.clone()));
    drop(app.defer_repository_reconciliation(repository.clone()));
    assert_eq!(app.pending_repository_reconciliation, vec![repository]);
    app.shared_views.structural_pass_count.set(0);

    drop(app.update(Message::ReportedTitleSaveDue));

    assert!(app.pending_repository_reconciliation.is_empty());
    assert_eq!(app.shared_views.structural_pass_count.get(), 1);
    // The armed message finds nothing left to do.
    drop(app.update(Message::RepositoryReconciliationDue));
    assert_eq!(app.shared_views.structural_pass_count.get(), 1);
}

/// A connection that delivers the registry's model is a message like any
/// other: the loads waiting for their reconciliation get it first, against
/// the model they loaded under, and the connection then reconciles all.
#[test]
fn a_connection_while_loads_wait_reconciles_them_first() {
    let (mut app, _project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(held_project(&repository));
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(app.workspace_model.identity);
    drop(app.defer_repository_reconciliation(repository.clone()));
    app.shared_views.structural_pass_count.set(0);
    let mut model = app.workspace_model.clone();
    model.sequence += 1;

    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::ConnectedClosed {
            proof: None,
            model,
            closed: Vec::new(),
        },
    ))));

    assert!(app.pending_repository_reconciliation.is_empty());
    assert_eq!(
        app.shared_views.structural_pass_count.get(),
        2,
        "the waiting repository pass, then the connection's complete one"
    );
    drop(app.update(Message::RepositoryReconciliationDue));
    assert_eq!(app.shared_views.structural_pass_count.get(), 2);
}

/// Without a registry a repository load has nothing to reconcile against,
/// so it schedules nothing: connecting reconciles every project.
#[test]
fn a_load_before_the_registry_answers_defers_nothing() {
    let (mut app, _project, repository) = app_with_project();
    assert_eq!(app.workspace_model.identity, NO_REGISTRY);
    drop(app.defer_repository_reconciliation(repository));
    assert!(app.pending_repository_reconciliation.is_empty());
}

/// The registry can commit other windows' edits between this window's last
/// observed edge and its open: the confirming receipt then carries a later
/// sequence. The row is still the one held, so nothing is projected, but
/// the model's clock and the row's fence move to that sequence.
#[test]
fn a_confirming_receipt_ahead_of_the_model_advances_only_its_clocks() {
    let (mut app, _project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.sequence = 7;
    app.workspace_model.projects.push(held_project(&repository));
    let held = app.workspace_model.clone();
    app.shared_views.topology_build_count.set(0);
    app.shared_views.structural_pass_count.set(0);

    drop(app.update(Message::WorkspaceModelObserved(Box::new(
        ModelUpdate::Committed {
            receipt: EditReceipt {
                identity: held.identity,
                sequence: 12,
                effects: EditEffects {
                    projects: vec![held_project(&repository)],
                    ..Default::default()
                },
            },
            edit: ModelEdit::OpenProject {
                repository: repository.clone(),
                name: "repo".into(),
                kind: ProjectKind::Git,
            },
            views: ViewChanges::default(),
        },
    ))));

    // Discovery is not primed, so a save would have built a topology.
    assert_eq!(app.shared_views.structural_pass_count.get(), 0);
    assert_eq!(app.shared_views.topology_build_count.get(), 0);
    assert_eq!(app.workspace_model.sequence, 12);
    assert_eq!(
        app.shared_views.metadata_revisions[&MetadataKey::Project(repository.clone())],
        12
    );
    assert_eq!(
        WorkspaceModel {
            sequence: held.sequence,
            ..app.workspace_model.clone()
        },
        held
    );
}

#[test]
fn a_window_with_a_metadata_label_adopts_the_shared_checkout_name() {
    let (mut app, project, _) = app_with_project();
    let repository = PathBuf::from("/device/git-metadata");
    app.sidebar_model.projects[0].repository = repository.clone();
    app.sidebar_model.projects[0].kind = ProjectKind::Git;
    app.sidebar_model.projects[0].set_name("git-metadata".into());
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        name: "primary".into(),
        ..held_project(&repository)
    });
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(model.identity);
    app.workspace_model = model.into();
    let published = intercept_publishes(&mut app);
    let channel = ChannelId::new();

    // Even before the next projection, a channel must not write back the
    // fallback label still visible in this window.
    app.publish_channel_creation(channel, project);
    assert!(matches!(
        drain(&published).as_slice(),
        [ModelEdit::OpenProject { name, .. }, ModelEdit::CreateChannel { id, .. }]
            if name == "primary" && *id == channel
    ));
    drop(app.reconcile_workspace_model());
    assert_eq!(app.sidebar_model.project(project).unwrap().name, "primary");

    app.workspace_model.projects[0].name = "git-metadata".into();
    drop(app.reconcile_workspace_model());
    assert_eq!(app.sidebar_model.project(project).unwrap().name, "primary");
    // A channel opened before the registry sees this window's correction
    // must publish the checkout name, not the old name in its snapshot.
    app.publish_channel_creation(channel, project);
    assert!(matches!(
        drain(&published).as_slice(),
        [ModelEdit::OpenProject { name, .. }, ModelEdit::CreateChannel { id, .. }]
            if name == "primary" && *id == channel
    ));
}

/// A channel this window introduces names its project. When the registry
/// already holds that project, the channel alone is sent. A missing project
/// is opened first.
#[test]
fn introducing_a_channel_opens_its_project_only_when_the_registry_lacks_it() {
    let (mut app, project, repository) = app_with_project();
    app.sidebar_model.projects[0] = app.sidebar_model.projects[0]
        .clone()
        .with_kind(ProjectKind::Git);
    let id = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(local(id, project, "mine", 4));
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(ModelProject {
        name: "known to the registry".into(),
        ..held_project(&repository)
    });
    app.sidebar_model.projects[0].set_name("local checkout".into());
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(app.workspace_model.identity);
    let published = intercept_publishes(&mut app);

    // Seeding the channel's view is the same either way.
    let introduced = |published: &TestModelRequests| {
        drain(published)
            .into_iter()
            .filter(|edit| !matches!(edit, ModelEdit::SeedView { .. }))
            .collect::<Vec<_>>()
    };
    drop(app.reconcile_workspace_model());
    assert!(matches!(
        introduced(&published).as_slice(),
        [ModelEdit::CreateChannel { id: created, .. }] if *created == id
    ));

    app.workspace_model.projects.clear();
    drop(app.reconcile_workspace_model());
    assert!(matches!(
        introduced(&published).as_slice(),
        [
            ModelEdit::OpenProject { repository: opened, .. },
            ModelEdit::CreateChannel { id: created, .. },
        ] if *opened == repository && *created == id
    ));
}

/// A load skips opening a project the registry it knows holds. If that
/// registry is then replaced, its successor was never told; joining it
/// sends the open the load skipped, for loaded projects only.
/// Reconnecting to the same registry, or joining one that holds the
/// project, sends nothing.
#[test]
fn joining_a_replacement_registry_reopens_projects_it_lacks() {
    let (mut app, project, repository) = app_with_project();
    app.sidebar_model.projects[0] = app.sidebar_model.projects[0]
        .clone()
        .with_kind(ProjectKind::Git);
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.projects.push(held_project(&repository));
    let first = app.workspace_model.clone();
    Arc::make_mut(&mut app.durable).workspace_model_identity = Some(first.identity);
    let published = intercept_publishes(&mut app);
    app.publish_project_opened(project);
    assert!(drain(&published).is_empty());

    let open = ModelEdit::OpenProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
    };
    let opens = |edits: Vec<ModelEdit>| edits.into_iter().filter(|edit| *edit == open).count();
    let mut reconnected = first.clone();
    reconnected.projects.clear();
    reconnected.sequence += 1;
    drop(app.apply_workspace_model_update(connected(reconnected)));
    assert_eq!(
        opens(drain(&published)),
        0,
        "the same registry already answered for its own project rows"
    );

    // Beside it: a project still loading, one whose checkout a later read
    // could not reach, one this window closed, and one the successor
    // tombstoned. None of them is opened.
    let others = ["loading", "unreachable", "closed", "tombstoned"].map(|name| {
        let repository = PathBuf::from(format!("/{name}/.git"));
        let mut row = SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            name.into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        );
        if name != "loading" {
            app.project_ui.opened.insert(repository.clone());
        }
        if name == "unreachable" {
            row.unreachable = Some("the checkout is gone".into());
        }
        if name == "closed" {
            app.project_ui.closed.insert(repository.clone());
        }
        if name == "tombstoned" {
            // Being reopened, so the successor's tombstone does not close
            // it: only the tombstone itself keeps a plain open from going.
            app.project_ui.reopening.insert(
                row.id,
                super::super::project_ui::ProjectReopenTarget {
                    repository: repository.clone(),
                    observed: None,
                },
            );
        }
        app.sidebar_model.projects.push(row);
        repository
    });
    let mut successor = registry(Vec::new());
    successor.closed_projects.push(others[3].clone());
    drop(app.apply_workspace_model_update(connected(successor)));
    let edits = drain(&published);
    assert!(
        !edits.iter().any(|edit| matches!(edit,
            ModelEdit::OpenProject { repository, .. } if others.contains(repository))),
        "{edits:?}"
    );
    assert_eq!(opens(edits), 1);

    let mut holding = registry(Vec::new());
    holding.projects.push(held_project(&repository));
    drop(app.apply_workspace_model_update(connected(holding)));
    assert_eq!(opens(drain(&published)), 0);

    // Only a complete pass introduces: a repository pass leaves it owed.
    app.workspace_model.projects.clear();
    app.shared_views.unintroduced_projects = true;
    drop(app.reconcile_workspace_model_for_repository(&repository));
    assert_eq!(opens(drain(&published)), 0);
    assert!(app.shared_views.unintroduced_projects);
    drop(app.reconcile_workspace_model());
    assert_eq!(opens(drain(&published)), 1);
    assert!(!app.shared_views.unintroduced_projects);
}

/// Before a window has shared a channel, the registry's silence about that
/// channel carries no information at all. Retiring on it would tombstone the
/// cards inside a channel nobody deleted, so the channel is published
/// instead - which is also the whole migration for a workspace that predates
/// the registry.
#[test]
fn a_window_joining_with_an_unshared_channel_keeps_and_publishes_it() {
    let (mut app, project, repository) = app_with_project();
    let id = ChannelId::new();
    let conversation = app.durable.cards[0].id;
    let mut channel = local(id, project, "mine", 0);
    channel.title_source = crate::model::ChannelTitleSource::Prompt;
    channel.cards = vec![conversation];
    channel.focused = Some(conversation);
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let published = intercept_publishes(&mut app);

    let _ = app.apply_workspace_model_update(connected(registry(Vec::new())));

    let kept = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .expect("a registry that never held a channel cannot retire it");
    assert_eq!(
        kept.cards,
        vec![conversation],
        "the cards inside it are untouched"
    );
    assert!(
        app.durable
            .cards
            .iter()
            .find(|card| card.id == conversation)
            .is_some_and(|card| card.existence.is_open()),
        "nothing was tombstoned"
    );
    let edits = drain(&published);
    assert!(edits.iter().any(|edit| matches!(edit,ModelEdit::SeedView{scope,panes,..} if *scope==crate::workspace_model::views::Scope::Channel(id) && panes.iter().any(|pane|pane.id==conversation))));
    assert_eq!(
        edits
            .into_iter()
            .filter(|edit| !matches!(edit, ModelEdit::SeedView { .. }))
            .collect::<Vec<_>>(),
        vec![
            ModelEdit::OpenProject {
                kind: Default::default(),
                repository: repository.clone(),
                name: "repo".into(),
            },
            ModelEdit::CreateChannel {
                id,
                repository,
                // The title the user has already seen, not an empty one: a
                // channel being introduced is not a channel being created.
                title: "mine".into(),
                title_source: crate::model::ChannelTitleSource::Prompt,
                checkout: None,
            },
        ],
        "the project comes first, or the channel would have no owner"
    );
}

#[test]
fn saved_checkouts_publish_absent_worktrees_and_confirmed_main_checkouts() {
    let checkout = git_checkout().expect("git initializes a temporary repository");
    let main_checkout = checkout.path().canonicalize().unwrap();
    let repository = main_checkout.join(".git");
    let (mut app, project, _) = app_with_project();
    app.sidebar_model.projects[0].repository = repository.clone();
    let removed = ChannelId::new();
    let main = ChannelId::new();
    let removed_checkout = main_checkout.join("removed-worktree");
    let mut gone = local(removed, project, "gone", 0);
    gone.checkout = Some(removed_checkout.clone());
    let mut primary = local(main, project, "main checkout", 1);
    primary.checkout = Some(main_checkout);
    Arc::make_mut(&mut app.durable)
        .channels
        .extend([gone, primary]);
    let published = intercept_publishes(&mut app);
    let mut replacement = registry(Vec::new());
    replacement.projects.push(held_project(&repository));

    drop(app.apply_workspace_model_update(connected(replacement)));

    let created = drain(&published)
        .into_iter()
        .filter(|edit| matches!(edit, ModelEdit::CreateChannel { .. }))
        .collect::<Vec<_>>();
    let mut missing_row = shared(removed, &repository, "gone", 1);
    missing_row.checkout = Some(removed_checkout);
    let main_row = shared(main, &repository, "main checkout", 2);
    assert_eq!(
        created,
        [
            create_channel_edit(&missing_row),
            create_channel_edit(&main_row)
        ]
    );

    for row in [missing_row, main_row] {
        let receipt = published_channel(&app, &row);
        drop(app.apply_workspace_model_update(receipt));
        let saved = app
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == row.id)
            .unwrap();
        assert!(saved.shared);
        assert_eq!(saved.checkout, row.checkout);
    }
}

#[test]
fn a_saved_checkout_awaits_its_project_before_publication() {
    use crate::workspace_model::views::Scope;

    let main = git_checkout().expect("git initializes the project's repository");
    let root = main.path().canonicalize().unwrap();
    let repository = root.join(".git");
    let checkout = root.join("saved-worktree");
    let (mut app, project, _) = app_with_project();
    app.sidebar_model.projects.clear();
    let id = ChannelId::new();
    let scope = Scope::Channel(id);
    let mut channel = local(id, project, "saved", 1);
    channel.checkout = Some(checkout.clone());
    channel.cards = vec![app.durable.cards[0].id];
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let published = intercept_publishes(&mut app);

    drop(app.apply_workspace_model_update(connected(registry(Vec::new()))));

    assert_eq!(
        app.shared_views.awaiting_saved_checkouts.get(&scope),
        Some(&SavedCheckoutWait::Project)
    );
    assert!(!app.checkout_sharing_refused(id));
    assert!(!app.shared_views.scope_settled(&scope));
    assert!(app.shared_views_ready_for_startup());
    assert!(drain(&published).iter().all(|edit| !matches!(
        edit,
        ModelEdit::CreateChannel { .. }
            | ModelEdit::SeedView {
                scope: Scope::Channel(_),
                ..
            }
    )));

    let load = app.repository_load_task(root, Some(project), false);
    let loaded = first_message(load).expect("the project loads into the sidebar");
    drop(app.update(loaded));
    drop(app.reconcile_pending_repositories());
    let edits = drain(&published);
    assert!(edits.iter().any(|edit| matches!(edit,
        ModelEdit::CreateChannel { id: sent, repository: owner, checkout: Some(path), .. }
            if *sent == id && owner == &repository && path == &checkout)));
    assert!(!edits.iter().any(|edit| matches!(edit,
        ModelEdit::SeedView { scope: seeded, .. } if seeded == &scope)));
    assert!(!app.checkout_sharing_refused(id));
    assert!(matches!(
        app.shared_views.awaiting_saved_checkouts.get(&scope),
        Some(SavedCheckoutWait::Publication { retry: false, .. })
    ));
}

#[test]
fn a_saved_channel_waits_for_its_checkout_and_then_shares_its_panes() {
    use crate::workspace_model::views::Scope;

    let main = git_checkout().expect("git initializes the project's repository");
    let repository = main.path().canonicalize().unwrap().join(".git");
    let foreign = git_checkout().expect("git initializes a foreign repository");
    let checkout = foreign.path().canonicalize().unwrap();
    let (mut app, project, _) = app_with_project();
    app.sidebar_model.projects[0].repository = repository.clone();
    let id = ChannelId::new();
    let scope = Scope::Channel(id);
    let pane = app.durable.cards[0].id;
    let mut channel = local(id, project, "feature", 4);
    channel.checkout = Some(checkout.clone());
    channel.shared = true;
    channel.cards = vec![pane];
    channel.focused = Some(pane);
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(channel);
    durable.active_channel = Some(id);
    durable.workspace_model_identity = Some(uuid::Uuid::new_v4());
    let published = intercept_publishes(&mut app);
    let mut replacement = registry(Vec::new());
    replacement.projects.push(held_project(&repository));

    drop(app.apply_workspace_model_update(connected(replacement)));

    assert!(app.shared_views_ready_for_startup());
    assert!(app.shared_views.scope_settled(&scope));
    assert!(app.checkout_sharing_refused(id));
    let edits = drain(&published);
    assert!(
        !edits
            .iter()
            .any(|edit| matches!(edit, ModelEdit::CreateChannel { .. }))
    );
    let seeds_channel = |edit: &ModelEdit| matches!(edit, ModelEdit::SeedView { scope: seeded, .. } if seeded == &scope);
    assert!(!edits.iter().any(seeds_channel));
    let kept = &app.durable.channels[0];
    assert!(!kept.shared);
    assert_eq!(kept.checkout.as_ref(), Some(&checkout));
    assert_eq!(kept.cards, [pane]);
    assert_eq!(app.durable.active_channel, Some(id));
    // It says another folder holds the place, and offers no Recreate there.
    let held = app
        .missing_checkout(id)
        .expect("a held channel explains itself");
    assert_eq!(
        held.absence,
        super::super::channel_ui::missing_checkout::Absence::Occupied
    );
    assert!(!held.recreatable());
    assert!(held.notice().starts_with("This channel isn't shared: "));
    let reason = format!(" is a different folder, not the {} worktree.", held.label());
    assert!(held.notice().ends_with(&reason));
    assert_eq!(held.detail, None);

    assert!(
        !app.shared_views
            .saved_checkout_retry_failures
            .contains(&scope)
    );
    let retry = || {
        Message::MissingCheckout(
            super::super::channel_ui::missing_checkout::Action::RetrySharing(id),
        )
    };
    drop(app.update(retry()));
    assert!(app.checkout_sharing_refused(id));
    assert!(
        app.shared_views
            .saved_checkout_retry_failures
            .contains(&scope)
    );
    // The retry shows as in progress for a moment, though it answered at once.
    assert!(app.missing_checkout(id).expect("still held").retrying);
    drop(app.update(Message::MissingCheckout(
        super::super::channel_ui::missing_checkout::Action::RetryShown(id),
    )));
    // A retry that fails again says so, and why, rather than leaving the
    // banner as it was.
    let blocked = app.missing_checkout(id).expect("still held");
    assert!(!blocked.retrying);
    assert!(blocked.notice().starts_with("Still blocked: "));
    assert!(blocked.notice().ends_with(&reason));
    assert!(
        !drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::CreateChannel { .. }) || seeds_channel(edit))
    );

    // Freeing the path makes it a valid absent checkout. The next repository
    // reconciliation can publish it without requiring a registry restart.
    foreign.close().unwrap();
    drop(app.update(retry()));
    let mut row = shared(id, &repository, "feature", 1);
    row.checkout = Some(checkout);
    let edits = drain(&published);
    assert!(edits.contains(&create_channel_edit(&row)));
    assert!(!edits.iter().any(seeds_channel));

    let receipt = published_channel(&app, &row);
    drop(app.apply_workspace_model_update(receipt));
    assert!(drain(&published).iter().any(|edit| matches!(edit,
        ModelEdit::SeedView { scope: seeded, panes, .. }
            if seeded == &scope && panes.iter().any(|saved| saved.id == pane))));
    let shared = &app.durable.channels[0];
    assert!(shared.shared);
    assert!(!app.checkout_sharing_refused(id));
    assert!(
        !app.shared_views
            .saved_checkout_retry_failures
            .contains(&scope)
    );
    assert_eq!(shared.checkout, row.checkout);
    assert_eq!(shared.cards, [pane]);
}

/// A folder that still claims to be the project's worktree is not "a
/// different folder": its link is broken, and the window says it couldn't be
/// confirmed instead, with Git's reason under Details.
#[test]
fn only_a_folder_that_does_not_claim_the_worktree_counts_as_occupying_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let repository = root.join("main/.git");
    let administrative = repository.join("worktrees/reporting");
    std::fs::create_dir_all(&administrative).unwrap();
    let checkout = root.join("reporting");
    std::fs::create_dir_all(&checkout).unwrap();
    std::fs::write(
        administrative.join("gitdir"),
        format!("{}\n", checkout.join(".git").display()),
    )
    .unwrap();
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\n", administrative.display()),
    )
    .unwrap();
    assert!(super::claims_worktree(&repository, &checkout));

    // Git forgot it, but the folder still names this repository.
    std::fs::remove_dir_all(&administrative).unwrap();
    assert!(super::claims_worktree(&repository, &checkout));

    let plain = root.join("notes");
    std::fs::create_dir_all(&plain).unwrap();
    assert!(!super::claims_worktree(&repository, &plain));

    // A plain folder put where a worktree was deleted claims nothing, though
    // Git still records the worktree there until it prunes it.
    std::fs::create_dir_all(&administrative).unwrap();
    std::fs::write(
        administrative.join("gitdir"),
        format!("{}\n", checkout.join(".git").display()),
    )
    .unwrap();
    std::fs::remove_file(checkout.join(".git")).unwrap();
    std::fs::write(checkout.join("notes.md"), "Draft figures\n").unwrap();
    assert!(!super::claims_worktree(&repository, &checkout));

    // Git can write the pointer relative to the checkout.
    let relative = root.join("relative");
    std::fs::create_dir_all(&relative).unwrap();
    std::fs::write(
        relative.join(".git"),
        "gitdir: ../main/.git/worktrees/relative\n",
    )
    .unwrap();
    assert!(super::claims_worktree(&repository, &relative));

    let foreign = root.join("foreign");
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(
        foreign.join(".git"),
        "gitdir: /elsewhere/.git/worktrees/foreign\n",
    )
    .unwrap();
    assert!(!super::claims_worktree(&repository, &foreign));
}

/// What the window hears once the daemon refuses `request`, a saved channel's
/// publication.
fn refused_by_the_daemon(request: ModelRequest) -> ModelUpdate {
    let expected = request.edit.clone();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let received: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            received.request,
            ClientRequest::ApplyWorkspaceEdit { edit: expected }
        );
        publisher_reply(
            peer,
            proof,
            received.request_id,
            ServerMessage::Error(ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "The saved checkout belongs to another repository",
                false,
            )),
        );
    });
    let (requests, receiver) = async_channel::unbounded();
    requests.try_send(request).unwrap();
    drop(requests);
    let (updates, received) = async_channel::unbounded();
    let mut pending = None;
    let _ = publish_with_client(&updates, &receiver, &mut pending, &mut client);
    server.join().unwrap();
    assert!(pending.is_none());
    received.try_recv().unwrap()
}

/// A folder that took the worktree's place after this window looked is found
/// when the daemon refuses, so the channel doesn't say its worktree was
/// removed, nor offer to make it where that folder is. Retry sharing says why
/// it can't start, rather than showing a retry that never ran.
#[test]
fn a_refused_checkout_says_what_is_there_and_why_a_retry_cannot_start() {
    use super::super::channel_ui::missing_checkout::{Absence, Action};

    let (mut app, project, repository) = app_with_project();
    let fixture = tempfile::tempdir().unwrap();
    let checkout = fixture.path().join("saved-worktree");
    let id = ChannelId::new();
    let mut channel = local(id, project, "saved", 1);
    channel.checkout = Some(checkout.clone());
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let published = intercept_publishes(&mut app);
    let mut replacement = registry(Vec::new());
    replacement.projects.push(held_project(&repository));
    drop(app.apply_workspace_model_update(connected(replacement)));
    let request = std::iter::from_fn(|| published.try_recv_request().ok())
        .find(|request| matches!(request.edit, ModelEdit::CreateChannel { id: sent, .. } if sent == id))
        .unwrap();

    std::fs::create_dir(&checkout).unwrap();
    drop(app.apply_workspace_model_update(refused_by_the_daemon(request)));
    let held = app.missing_checkout(id).expect("the channel is held");
    assert_eq!(held.absence, Absence::Occupied);
    assert!(!held.recreatable());
    // The project lists nothing yet, which can't say Git forgot a folder that
    // still claims to be the worktree.
    app.shared_views.refused_saved_checkouts.insert(
        crate::workspace_model::views::Scope::Channel(id),
        CheckoutRefusal::Failed {
            error: "not confirmed".into(),
            present: true,
        },
    );
    let held = app.missing_checkout(id).expect("still held");
    assert_eq!(held.absence, Absence::Unverified);

    let registry = std::mem::replace(&mut app.workspace_model.identity, NO_REGISTRY);
    drop(app.update(Message::MissingCheckout(Action::RetrySharing(id))));
    assert!(!app.missing_checkout(id).expect("still held").retrying);
    assert_eq!(
        app.notices
            .entries
            .back()
            .map(|entry| entry.notice.message.clone()),
        Some(
            "Can't reach the background service. Retry sharing once it's connected again."
                .to_owned()
        )
    );
    app.workspace_model.identity = registry;
    assert!(app.retry_saved_checkout_sharing(id).is_ok());
}

#[test]
fn a_daemon_checkout_refusal_releases_startup_without_seeding_the_channel() {
    use crate::workspace_model::views::Scope;

    let (mut app, project, repository) = app_with_project();
    let fixture = tempfile::tempdir().unwrap();
    let checkout = fixture.path().join("saved-worktree");
    let id = ChannelId::new();
    let scope = Scope::Channel(id);
    let mut channel = local(id, project, "saved", 1);
    channel.checkout = Some(checkout.clone());
    channel.cards = vec![app.durable.cards[0].id];
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let published = intercept_publishes(&mut app);
    let mut replacement = registry(Vec::new());
    replacement.projects.push(held_project(&repository));
    drop(app.apply_workspace_model_update(connected(replacement)));

    let request = std::iter::from_fn(|| published.try_recv_request().ok())
        .find(|request| matches!(request.edit, ModelEdit::CreateChannel { id: sent, .. } if sent == id))
        .unwrap();
    assert!(!app.shared_views_ready_for_startup());
    let refusal = refused_by_the_daemon(request);
    drop(app.apply_workspace_model_update(refusal.clone()));

    assert!(app.shared_views_ready_for_startup());
    assert!(app.checkout_sharing_refused(id));
    // The daemon's refusal is not taken for another folder in the way.
    assert_ne!(
        app.missing_checkout(id).map(|held| held.absence),
        Some(super::super::channel_ui::missing_checkout::Absence::Occupied)
    );
    assert_eq!(app.durable.channels[0].checkout.as_ref(), Some(&checkout));
    drop(app.reconcile_workspace_model());
    assert!(!drain(&published).iter().any(|edit| matches!(edit,
        ModelEdit::CreateChannel { id: sent, .. } if *sent == id)));

    drop(app.retry_saved_checkout_sharing(id).unwrap());
    let pending = app.shared_views.awaiting_saved_checkouts[&scope];
    // A retry waiting on the daemon shows as in progress until it answers.
    assert!(app.missing_checkout(id).expect("still held").retrying);
    drop(app.apply_workspace_model_update(refusal));
    assert_eq!(app.shared_views.awaiting_saved_checkouts[&scope], pending);
    assert!(
        !app.shared_views
            .saved_checkout_retry_failures
            .contains(&scope)
    );
    assert!(app.shared_views_ready_for_startup());
    assert!(!drain(&published).iter().any(|edit| matches!(edit,
        ModelEdit::SeedView { scope: seeded, .. } if seeded == &scope)));
    let SavedCheckoutWait::Publication {
        attempt,
        retry: true,
    } = pending
    else {
        panic!("the explicit retry waits for publication");
    };
    drop(
        app.apply_workspace_model_update(ModelUpdate::SavedCheckoutRefused {
            channel: id,
            attempt,
            refusal: CheckoutRefusal::Failed {
                error: "The saved checkout is still unavailable".into(),
                present: false,
            },
        }),
    );
    assert!(app.checkout_sharing_refused(id));
    assert!(
        app.shared_views
            .saved_checkout_retry_failures
            .contains(&scope)
    );
    // The daemon's reason is kept for the banner's details.
    let held = app.missing_checkout(id).expect("still held");
    assert!(!held.retrying);
    assert_eq!(
        held.detail.as_deref(),
        Some("The saved checkout is still unavailable")
    );
    assert!(held.notice().starts_with("Still blocked: "));
}

fn published_channel(app: &Cagents, row: &ModelChannel) -> ModelUpdate {
    published(
        create_channel_edit(row).into(),
        EditReceipt {
            identity: app.workspace_model.identity,
            sequence: app.workspace_model.sequence + 1,
            effects: channel_effect(row.clone()),
        },
        vec![],
    )
}

/// Once this window has recorded that the registry holds a channel, the
/// registry's silence about it does mean something: it was deleted somewhere
/// else, and this window honours that through its own deletion path.
#[test]
fn a_window_joining_after_a_shared_channel_was_deleted_elsewhere_retires_it() {
    let (mut app, project, _repository) = app_with_project();
    let id = ChannelId::new();
    let conversation = app.durable.cards[0].id;
    let identity = uuid::Uuid::new_v4();
    let mut channel = local(id, project, "shared then deleted", 4);
    channel.shared = true;
    channel.cards = vec![conversation];
    channel.focused = Some(conversation);
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(channel);
    durable.workspace_model_identity = Some(identity);
    let published = intercept_publishes(&mut app);

    let _ = app.apply_workspace_model_update(connected(WorkspaceModel {
        identity,
        ..registry(Vec::new())
    }));

    let _ = app.handle_channel_ui(super::super::channel_ui::Action::SessionsClosed(
        id,
        uuid::Uuid::new_v4(),
        Ok(()),
    ));

    assert!(
        !app.durable.channels.iter().any(|channel| channel.id == id),
        "a channel this window shared and the registry no longer has was \
             deleted elsewhere"
    );
    assert!(
        app.durable
            .cards
            .iter()
            .find(|card| card.id == conversation)
            .is_some_and(|card| !card.existence.is_open()),
        "it retires through the local deletion path, which tombstones its \
             cards rather than erasing them"
    );
    // The retirement goes through `delete_channel`, which publishes the
    // deletion right back - a no-op the registry answers cheaply, and the
    // price of one deletion path that behaves identically whoever asked.
    // What must never happen is a create: that would argue with a deletion
    // and resurrect the channel in every other window.
    assert!(
        !drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::CreateChannel { .. })),
        "a deletion is honoured, never argued with by republishing"
    );
}

/// A shared flag is a claim about one registry. A replaced daemon or a wiped
/// data directory is a different registry, so every flag is stale and
/// nothing may be retired on its authority.
#[test]
fn a_replaced_registry_retires_nothing_and_is_told_what_this_window_has() {
    let (mut app, project, _repository) = app_with_project();
    let id = ChannelId::new();
    let mut channel = local(id, project, "mine", 4);
    channel.shared = true;
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels.push(channel);
    durable.workspace_model_identity = Some(uuid::Uuid::new_v4());
    let published = intercept_publishes(&mut app);

    let replacement = registry(Vec::new());
    let identity = replacement.identity;
    let _ = app.apply_workspace_model_update(connected(replacement));

    let kept = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .expect("a registry this window never shared with cannot retire it");
    assert!(
        !kept.shared,
        "the flag was a claim about the registry that is gone"
    );
    assert_eq!(app.durable.workspace_model_identity, Some(identity));
    assert!(
        drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::CreateChannel { id: published, .. } if *published == id)),
        "the replacement registry is told about it instead"
    );
}

/// Publisher replies and observer echoes use separate connections. A saved
/// channel can receive its real rank before its create echo reaches the
/// observer; a later channel's reply must not make that first one pending.
#[test]
fn startup_republication_keeps_ranked_channels_stable_when_create_echoes_arrive_late() {
    fn ranks(app: &Cagents) -> Vec<(ChannelId, u32)> {
        crate::sidebar::channels_in_display_order(&app.sidebar_model.projects[0].channels)
            .into_iter()
            .map(|channel| (channel.id, channel.ordinal))
            .collect()
    }
    let (mut app, project, repository) = app_with_project();
    let first = ChannelId::new();
    let second = ChannelId::new();
    let mut first_saved = local(first, project, "Saved first", 20);
    first_saved.shared = true;
    let mut second_saved = local(second, project, "Saved second", 21);
    second_saved.shared = true;
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels = vec![first_saved, second_saved];
    durable.active_channel = Some(second);
    durable.workspace_model_identity = Some(uuid::Uuid::new_v4());
    assert_eq!(app.workspace_model.identity, NO_REGISTRY);
    let published = intercept_publishes(&mut app);
    let replacement = registry(Vec::new());
    drop(app.apply_workspace_model_update(connected(replacement)));
    let edits = drain(&published);
    let creates = edits
        .iter()
        .filter_map(|edit| match edit {
            ModelEdit::CreateChannel { id, .. } => Some((*id, edit.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        creates.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [first, second]
    );
    assert!(
        app.workspace_model.channels.is_empty(),
        "publication is not an observer acknowledgement"
    );
    let opened = observed_project(
        &app.workspace_model,
        1,
        &repository,
        "repo",
        ProjectKind::Git,
        false,
    );
    drop(app.apply_workspace_model_update(opened));

    // The publisher reply may beat the equivalent observer delta.
    let first_reply = rank_receipt(&app, first, 1, 2);
    drop(app.apply_workspace_model_update(first_reply));
    assert_eq!(ranks(&app), [(second, 2), (first, 1)]);
    let first_snapshot = app.workspace_model.clone();
    let second_reply = rank_receipt(&app, second, 2, 4);
    drop(app.apply_workspace_model_update(second_reply));
    assert_eq!(
        ranks(&app),
        [(second, 2), (first, 1)],
        "a late echo cannot overwrite the first authoritative rank"
    );
    // The observer took this A-only read before B's publisher committed.
    // The later B receipt fences B's row without advancing the snapshot floor.
    drop(app.apply_workspace_model_update(connected(first_snapshot)));
    assert_eq!(ranks(&app), [(second, 2), (first, 1)]);
    assert_eq!(app.durable.active_channel, Some(second));
    assert!(
        app.durable
            .channels
            .iter()
            .any(|channel| channel.id == second)
    );
    assert_eq!(app.shared_views.snapshot_sequence, 2);
    assert_eq!(app.workspace_model.sequence, 4);
    // Both observer deltas were delayed behind the publisher's replies.
    let first_echo = observed(
        &app.workspace_model,
        2,
        creates[0].1.clone(),
        channel_effect(shared(first, &repository, "Saved first", 1)),
    );
    drop(app.apply_workspace_model_update(first_echo));
    assert_eq!(ranks(&app), [(second, 2), (first, 1)]);
    let second_echo = observed(
        &app.workspace_model,
        4,
        creates[1].1.clone(),
        channel_effect(shared(second, &repository, "Saved second", 2)),
    );
    drop(app.apply_workspace_model_update(second_echo));
    assert_eq!(ranks(&app), [(second, 2), (first, 1)]);
    let mut settled = app.workspace_model.clone();
    settled.sequence = 5;
    settled.channels = vec![
        shared(first, &repository, "Saved first", 1),
        shared(second, &repository, "Saved second", 2),
    ];
    drop(app.apply_workspace_model_update(ModelUpdate::Read(settled)));
    assert_eq!(ranks(&app), [(second, 2), (first, 1)]);
    assert!(app.durable.channels.iter().all(|channel| channel.shared));
}

#[test]
fn delayed_rank_receipts_preserve_newer_metadata_and_do_not_revive_deleted_channels() {
    let (mut app, project, repository) = app_with_project();
    let id = ChannelId::new();
    app.workspace_model = registry(Vec::new()).into();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(local(id, project, "Original", 1));
    let receipt = rank_receipt(&app, id, 7, 2);
    let created = shared(id, &repository, "Original", 7);
    let echo = observed(
        &app.workspace_model,
        2,
        create_channel_edit(&created),
        channel_effect(created),
    );
    drop(app.apply_workspace_model_update(echo));
    let edit = ModelEdit::RetitleChannel {
        id,
        title: "Newer user title".into(),
    };
    let mut row = shared(id, &repository, "Newer user title", 7);
    row.title_source = crate::model::ChannelTitleSource::Manual;
    let changed = observed(&app.workspace_model, 3, edit, channel_effect(row));
    drop(app.apply_workspace_model_update(changed));
    assert_eq!(app.workspace_model.channel(id).unwrap().ordinal, 7);
    drop(app.apply_workspace_model_update(receipt.clone()));
    let canonical = app.workspace_model.channel(id).unwrap();
    assert_eq!(canonical.ordinal, 7);
    assert_eq!(canonical.title, "Newer user title");
    assert_eq!(app.workspace_model.sequence, 3);
    assert_eq!(app.shared_views.snapshot_sequence, 0);
    let local = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .unwrap();
    assert_eq!(local.ordinal, 7);
    assert_eq!(local.title, "Newer user title");
    assert!(local.shared);
    // A distinct remote creation brings its own assigned rank. Replaying
    // the older receipt changes neither this row nor the newer title.
    let remote = ChannelId::new();
    let row = shared(remote, &repository, "Remote channel", 8);
    let created = observed(
        &app.workspace_model,
        4,
        create_channel_edit(&row),
        channel_effect(row),
    );
    drop(app.apply_workspace_model_update(created));
    let before_duplicate = app.durable.channels.clone();
    drop(app.apply_workspace_model_update(receipt.clone()));
    assert_eq!(app.durable.channels, before_duplicate);
    assert_eq!(app.workspace_model.channel(remote).unwrap().ordinal, 8);
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == remote)
            .unwrap()
            .ordinal,
        8
    );
    let mut newer = app.workspace_model.clone();
    newer.sequence = 5;
    newer
        .channels
        .iter_mut()
        .find(|channel| channel.id == id)
        .unwrap()
        .ordinal = 9;
    newer
        .channels
        .iter_mut()
        .find(|channel| channel.id == remote)
        .unwrap()
        .ordinal = 10;
    drop(app.apply_workspace_model_update(ModelUpdate::Read(newer)));
    drop(app.apply_workspace_model_update(receipt.clone()));
    assert_eq!(app.workspace_model.channel(id).unwrap().ordinal, 9);
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .unwrap()
            .ordinal,
        9
    );
    // A real newer delete goes through the application's retirement path.
    let deleted = observed(
        &app.workspace_model,
        6,
        ModelEdit::DeleteChannel { id },
        EditEffects {
            removed_channels: vec![id],
            ..Default::default()
        },
    );
    drop(app.apply_workspace_model_update(deleted));
    assert!(app.workspace_model.channel(id).is_none());
    let durable = Arc::clone(&app.durable);
    let model = app.workspace_model.clone();
    drop(app.apply_workspace_model_update(receipt));
    assert_eq!(app.durable, durable);
    assert_eq!(app.workspace_model, model);
    assert!(app.workspace_model.channel(id).is_none());
}

#[test]
fn rank_receipts_repair_duplicate_proof_and_respect_registry_and_row_fences() {
    for invalid in ["unknown", "foreign", "stale", "newer-delete"] {
        let (mut app, project, repository) = app_with_project();
        let id = ChannelId::new();
        let row = shared(id, &repository, "Retained", 7);
        let mut initial = registry(vec![row.clone()]);
        initial.sequence = 5;
        let _initial_requests = intercept_publishes(&mut app);
        Arc::make_mut(&mut app.durable)
            .channels
            .push(local(id, project, &row.title, 7));
        drop(app.apply_workspace_model_update(connected(initial)));
        let mut stale = row;
        stale.title = "Older canonical title".into();
        let edit = create_channel_edit(&stale);
        let mut receipt = EditReceipt {
            identity: app.workspace_model.identity,
            sequence: 10,
            effects: channel_effect(stale),
        };
        match invalid {
            "unknown" => receipt.identity = NO_REGISTRY,
            "foreign" => receipt.identity = uuid::Uuid::new_v4(),
            "stale" => receipt.sequence = 4,
            "newer-delete" => {
                let deleted = observed(
                    &app.workspace_model,
                    10,
                    ModelEdit::DeleteChannel { id },
                    EditEffects {
                        removed_channels: vec![id],
                        ..Default::default()
                    },
                );
                drop(app.apply_workspace_model_update(deleted));
                assert!(app.workspace_model.channel(id).is_none());
                receipt.sequence = 9;
            }
            _ => unreachable!(),
        }
        let durable = Arc::clone(&app.durable);
        let current = app.workspace_model.clone();
        let before_snapshot = app.shared_views.snapshot_sequence;
        let requests = intercept_publishes(&mut app);
        let update = published(edit.into(), receipt, vec![]);
        drop(app.apply_workspace_model_update(update));
        assert_eq!(app.durable, durable, "{invalid}");
        assert_eq!(app.workspace_model, current, "{invalid}");
        assert_eq!(
            app.shared_views.snapshot_sequence, before_snapshot,
            "{invalid}"
        );
        assert!(drain(&requests).is_empty(), "{invalid}");
    }
    // A real acknowledgement repairs a missing canonical row even when the
    // local rank matches, but only a full snapshot can advance its floor.
    let (mut app, project, repository) = app_with_project();
    let id = ChannelId::new();
    app.workspace_model = registry(Vec::new()).into();
    app.workspace_model.sequence = 10;
    let mut local = local(id, project, "Retained", 7);
    local.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(local);
    app.refresh_sidebar_channels();
    assert!(app.workspace_model.channel(id).is_none());
    drop(app.apply_workspace_model_update(rank_receipt(&app, id, 7, 10)));
    assert_eq!(app.workspace_model.channel(id).unwrap().ordinal, 7);
    assert_eq!(app.shared_views.snapshot_sequence, 0);
    assert_eq!(app.durable.channels[0].ordinal, 7);
    assert!(app.durable.channels[0].shared);

    // A canonical receipt also establishes a channel never held by the
    // window, for example when a previously removed local row is recreated.
    let newly_seen = shared(ChannelId::new(), &repository, "Newly seen", 8);
    let _requests = intercept_publishes(&mut app);
    let update = published(
        create_channel_edit(&newly_seen).into(),
        EditReceipt {
            identity: app.workspace_model.identity,
            sequence: 11,
            effects: channel_effect(newly_seen.clone()),
        },
        vec![],
    );
    assert!(
        !app.durable
            .channels
            .iter()
            .any(|entry| entry.id == newly_seen.id)
    );
    drop(app.apply_workspace_model_update(update));
    assert_eq!(
        app.workspace_model.channel(newly_seen.id),
        Some(&newly_seen)
    );
    let adopted = app
        .durable
        .channels
        .iter()
        .find(|entry| entry.id == newly_seen.id)
        .unwrap();
    assert!(adopted.shared);
    assert_eq!(adopted.ordinal, 8);
    assert_eq!(adopted.title, "Newly seen");
}

/// The rank the registry assigns replaces the provisional one a local
/// creation started with, so the window that created a channel and the
/// window that adopted it agree on where it sorts. The same answer is the
/// proof the registry holds it.
#[test]
fn six_creations_stay_above_saved_mixed_rows_through_rank_leap_echoes_and_reopen() {
    use crate::sidebar::{SelectionRow, SidebarAction};
    use crate::workspace_model::{NavigationItem, NavigationOrder};
    fn channel_rows(app: &Cagents) -> Vec<ChannelId> {
        crate::sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false)
            .into_iter()
            .filter_map(|row| match row {
                SelectionRow::Channel(id) => Some(id),
                _ => None,
            })
            .collect()
    }
    let (mut app, project, repository) = app_with_project();
    // A connected publisher keeps a channel's seed pending until the
    // registry answers, as a running window's does.
    let (tx, _requests) = test_model_channel();
    app.workspace_model_tx = tx;
    let storage = tempfile::tempdir().unwrap();
    let database = storage.path().join("channel-order.sqlite3");
    let boot = crate::model::BootId::new("channel-order-reopen");
    let (session, _) = crate::session::SessionRuntime::open(&database, boot.clone()).unwrap();
    app.session = Some(session);
    let main = crate::model::WorktreeId::new();
    app.sidebar_model.projects[0].worktrees = vec![crate::sidebar::SidebarWorktree::from_durable(
        main,
        "/repo".into(),
        Some("main".into()),
    )];
    let saved: Vec<_> = (0..6)
        .map(|index| {
            let mut channel = local(
                ChannelId::new(),
                project,
                &format!("Saved {index}"),
                index + 20,
            );
            channel.shared = true;
            channel
        })
        .collect();
    Arc::make_mut(&mut app.durable).channels = saved.clone();
    let manual: Vec<_> = std::iter::once(NavigationItem::Worktree("/repo".into()))
        .chain(
            saved
                .iter()
                .map(|channel| NavigationItem::Channel(channel.id)),
        )
        .collect();
    app.workspace_model = registry(
        saved
            .iter()
            .map(|channel| shared(channel.id, &repository, &channel.title, channel.ordinal))
            .collect(),
    )
    .into();
    app.workspace_model.navigation_orders.push(NavigationOrder {
        repository: repository.clone(),
        items: manual.clone(),
    });
    drop(app.reconcile_workspace_model());
    // Put real user work in an existing channel before creating others.
    // Opening it through the actual update creates its inert native draft;
    // typing promotes the placeholder, without starting a provider.
    drop(
        app.update(Message::ChannelUi(super::super::channel_ui::Action::Open(
            saved[2].id,
        ))),
    );
    // Its composer waits until the channel's shared panes are admitted.
    assert!(app.workspace.cards().is_empty());
    app.acknowledge_view_edit(
        crate::workspace_model::views::Scope::Channel(saved[2].id),
        None,
    );
    drop(app.reconcile_shared_views());
    let draft_card = app.workspace.focused().expect("the old composer opens");
    let target = match app.cards.get(&draft_card) {
        Some(CardRuntime::Chat(runtime)) => runtime.target,
        _ => panic!("the channel's default pane must be a native draft"),
    };
    let draft = "Keep this edited draft  \nUnicode 🦀 and exact trailing spaces  ";
    drop(
        app.update(Message::ChatUi(super::super::chat_ui::Action::Composer(
            target,
            cosmic::widget::text_editor::Action::Edit(cosmic::widget::text_editor::Edit::Paste(
                Arc::new(draft.to_owned()),
            )),
        ))),
    );
    assert_eq!(app.persistent_workspace().chat_drafts[&draft_card], draft);
    let saved = app.durable.channels.clone();
    let published = intercept_publishes(&mut app);
    let mut created = Vec::new();
    for _ in 0..6 {
        drop(app.update(Message::ChannelUi(
            super::super::channel_ui::Action::Create(project),
        )));
        let id = app
            .durable
            .active_channel
            .expect("creation selects its exact new channel");
        created.push(id);
        // Inspect the real update's returned projection before any manual
        // refresh; the reveal task must address a row already mounted next frame.
        assert_eq!(
            &channel_rows(&app)[..created.len()],
            created.iter().rev().copied().collect::<Vec<_>>()
        );
        assert!(!app.modal_is_open());
        assert!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .unwrap()
                .focused
                .is_some(),
            "the new composer opens immediately"
        );
    }
    let edits = drain(&published);
    assert_eq!(
        edits
            .iter()
            .filter(|edit| matches!(edit, ModelEdit::CreateChannel { .. }))
            .count(),
        6
    );
    assert!(
        !edits.iter().any(|edit| matches!(
            edit,
            ModelEdit::ReorderNavigation { .. } | ModelEdit::ResetNavigation { .. }
        )),
        "creation must not rewrite the user's saved relative order"
    );
    // The first receipt can jump the registry's rank far beyond the
    // window's provisional ranks. Pending local creations stay above it.
    drop(app.apply_workspace_model_update(rank_receipt(&app, created[0], 600, 100)));
    assert_eq!(
        &channel_rows(&app)[..6],
        created.iter().rev().copied().collect::<Vec<_>>()
    );
    assert_eq!(
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == created[1])
            .unwrap()
            .ordinal,
        601
    );
    assert!(
        app.workspace_model.channel(created[1]).is_none(),
        "a provisional UI rank never claims a registry assignment"
    );
    for (index, id) in created.iter().enumerate().skip(1) {
        let row = shared(*id, &repository, "", 600 + index as u32);
        let echo = observed(
            &app.workspace_model,
            100 + index as u64,
            create_channel_edit(&row),
            channel_effect(row),
        );
        drop(app.apply_workspace_model_update(echo));
        drop(app.apply_workspace_model_update(rank_receipt(
            &app,
            *id,
            600 + index as u32,
            100 + index as u64,
        )));
        assert_eq!(
            &channel_rows(&app)[..6],
            created.iter().rev().copied().collect::<Vec<_>>(),
            "each acknowledgement preserves the still newer pending creations"
        );
        assert_ne!(app.next_provisional_ordinal(), PENDING_ORDINAL);
    }
    let mut settled = app.workspace_model.clone();
    settled.sequence = 200;
    drop(app.apply_workspace_model_update(connected(settled.clone())));
    let row = shared(created[0], &repository, "", 600);
    let echo = observed(
        &app.workspace_model,
        100,
        create_channel_edit(&row),
        channel_effect(row),
    );
    drop(app.apply_workspace_model_update(echo));
    assert_eq!(
        &channel_rows(&app)[..6],
        created.iter().rev().copied().collect::<Vec<_>>()
    );
    assert_eq!(app.sidebar_model.projects[0].navigation_order, manual);
    for original in &saved {
        assert_eq!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == original.id),
            Some(original),
            "saved channel data survives all six creations"
        );
    }
    let rows =
        crate::sidebar::visible_selection_rows(&app.sidebar_model, &app.sidebar_state, false);
    assert_eq!(rows[7], SelectionRow::Worktree(project, main));
    assert_eq!(app.persistent_workspace().chat_drafts[&draft_card], draft);
    assert!(app.shared_chat_has_local_work(draft_card));
    let before_restart = app.durable.channels.clone();
    // No explicit snapshot here: creation and model reconciliation must have
    // saved their own result through the production persistence path.
    let mut session = app.session.take().unwrap();
    session.shutdown();
    assert_eq!(session.last_error(), None);
    let (mut restored_session, restored) =
        crate::session::SessionRuntime::open(&database, boot).unwrap();
    let restored = restored.expect("the automatic writes saved this workspace");
    assert_eq!(restored.chat_drafts[&draft_card], draft);
    // Empty default composers are intentionally omitted from storage, so
    // compare identities/ranks and the edited channel's real membership.
    assert_eq!(
        restored
            .channels
            .iter()
            .map(|channel| (channel.id, channel.ordinal))
            .collect::<Vec<_>>(),
        before_restart
            .iter()
            .map(|channel| (channel.id, channel.ordinal))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        restored
            .channels
            .iter()
            .find(|channel| channel.id == saved[2].id),
        saved.iter().find(|channel| channel.id == saved[2].id)
    );
    let (mut reopened, _, _) = app_with_project();
    reopened.sidebar_model = app.sidebar_model.clone();
    for project in &mut reopened.sidebar_model.projects {
        project.channels.clear();
    }
    reopened.chat_ui = super::super::chat_ui::State::with_drafts(restored.chat_drafts.clone());
    reopened.durable = Arc::new(restored);
    reopened.workspace_model = settled.clone().into();
    reopened.refresh_sidebar_channels();
    assert_eq!(channel_rows(&reopened), channel_rows(&app));
    assert_eq!(reopened.durable.active_channel, created.last().copied());
    drop(
        reopened.update(Message::ChannelUi(super::super::channel_ui::Action::Open(
            saved[2].id,
        ))),
    );
    assert_eq!(reopened.workspace.focused(), Some(draft_card));
    assert_eq!(
        reopened.persistent_workspace().chat_drafts[&draft_card],
        draft
    );
    restored_session.shutdown();
    // Another window derives exactly the same order from authoritative IDs.
    let (mut peer, _, _) = app_with_project();
    peer.sidebar_model = app.sidebar_model.clone();
    peer.workspace_model = settled.into();
    drop(peer.reconcile_workspace_model());
    assert_eq!(channel_rows(&peer), channel_rows(&app));
    // Activity and ordinary reopening are not a creation or reorder intent.
    let before = channel_rows(&app);
    drop(app.handle_channel_ui(super::super::channel_ui::Action::Open(saved[2].id)));
    app.refresh_sidebar_channels();
    assert_eq!(channel_rows(&app), before);
    assert!(
        matches!(crate::sidebar::workspace_cycle(&app.sidebar_model, &app.sidebar_state)[0], SidebarAction::OpenChannel { channel_id } if channel_id == created[5])
    );
}

#[test]
fn canonical_remote_creations_and_pending_rank_ceiling_keep_newest_first_without_wrap() {
    let (mut app, project, repository) = app_with_project();
    app.workspace_model = registry(Vec::new()).into();
    let old = ChannelId::new();
    let mut high = local(old, project, "Last authoritative rank", PENDING_ORDINAL - 7);
    high.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(high);
    app.workspace_model.channels.push(shared(
        old,
        &repository,
        "Last authoritative rank",
        PENDING_ORDINAL - 7,
    ));
    let ids: Vec<_> = (0..6).map(|_| ChannelId::new()).collect();
    for (index, id) in ids.iter().enumerate() {
        let row = shared(
            *id,
            &repository,
            &format!("Remote {index}"),
            PENDING_ORDINAL - 6 + index as u32,
        );
        let edge = observed(
            &app.workspace_model,
            index as u64 + 1,
            create_channel_edit(&row),
            channel_effect(row),
        );
        drop(app.apply_workspace_model_update(edge));
        let rows =
            crate::sidebar::channels_in_display_order(&app.sidebar_model.projects[0].channels);
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids[..=index]
                .iter()
                .rev()
                .copied()
                .chain([old])
                .collect::<Vec<_>>()
        );
    }
    for (index, id) in ids.iter().enumerate() {
        assert_eq!(
            app.durable
                .channels
                .iter()
                .find(|channel| channel.id == *id)
                .unwrap()
                .ordinal,
            PENDING_ORDINAL - 6 + index as u32
        );
    }
    assert_eq!(
        app.next_provisional_ordinal(),
        PENDING_ORDINAL,
        "saturation stays explicitly pending rather than wrapping into an older authoritative rank"
    );
}

#[test]
fn the_registry_rank_replaces_the_provisional_one_and_records_the_sharing() {
    let (mut app, project, _repository) = app_with_project();
    let id = ChannelId::new();
    app.workspace_model = registry(Vec::new()).into();
    let provisional = app.next_provisional_ordinal();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(local(id, project, "", provisional));
    assert_ne!(provisional, 11);

    let _ = app.apply_workspace_model_update(rank_receipt(&app, id, 11, 1));

    let ranked = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == id)
        .unwrap();
    assert_eq!(ranked.ordinal, 11);
    assert!(
        ranked.shared,
        "the registry answered about it, so it holds it"
    );
}

/// A window reconciles on its own events too - a repository finishing
/// loading is one - and those can happen before any daemon has answered.
/// The cached model is empty then, and that emptiness is the window's own,
/// not a registry's: acting on it would publish prematurely and, for a
/// channel a previous session had shared, retire it against nobody's word.
#[test]
fn a_window_that_has_reached_no_registry_yet_neither_retires_nor_publishes() {
    let (mut app, project, _repository) = app_with_project();
    let id = ChannelId::new();
    let mut channel = local(id, project, "mine", 4);
    channel.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(channel);
    let published = intercept_publishes(&mut app);
    assert_eq!(app.workspace_model.identity, NO_REGISTRY);

    let _ = app.reconcile_workspace_model();

    assert!(
        app.durable.channels.iter().any(|channel| channel.id == id),
        "no registry has spoken, so nothing it did not say can be acted on"
    );
    assert!(drain(&published).is_empty());
}

/// Reconciling against a model whose navigation orders the sidebar already
/// shows leaves the sidebar's revision alone, so the navigation list keeps
/// its cache; a changed order still reaches the sidebar.
#[test]
fn reconciling_unchanged_navigation_orders_keeps_the_sidebar_revision() {
    use crate::sidebar::SharedRevisioned;
    use crate::workspace_model::{NavigationItem, NavigationOrder};

    let (mut app, _, repository) = app_with_project();
    let mut model = registry(Vec::new());
    model.projects.push(ModelProject {
        repository: repository.clone(),
        name: "repo".into(),
        kind: ProjectKind::Git,
        ordinal: 0,
    });
    model.navigation_orders.push(NavigationOrder {
        repository: repository.clone(),
        items: vec![NavigationItem::Worktree("/repo/worktree".into())],
    });
    app.workspace_model = model.into();
    drop(app.reconcile_workspace_model());
    assert_eq!(
        app.sidebar_model.projects[0].navigation_order,
        vec![NavigationItem::Worktree("/repo/worktree".into())]
    );
    let settled = SharedRevisioned::revision(&app.sidebar_model.projects);

    drop(app.reconcile_workspace_model());
    assert_eq!(
        SharedRevisioned::revision(&app.sidebar_model.projects),
        settled,
        "an order the sidebar already shows takes no new revision"
    );

    app.workspace_model.navigation_orders[0].items =
        vec![NavigationItem::Worktree("/repo/other".into())];
    drop(app.reconcile_workspace_model());
    assert_ne!(
        SharedRevisioned::revision(&app.sidebar_model.projects),
        settled
    );
    assert_eq!(
        app.sidebar_model.projects[0].navigation_order,
        vec![NavigationItem::Worktree("/repo/other".into())]
    );
}

/// A new shared channel and an agent change, as the observer reports a
/// spawn elsewhere: edges whose only consequence here is the complete
/// reconciliation that adopts what they installed.
fn spawn_burst(baseline: &WorkspaceModel, repository: &Path) -> (ChannelId, Vec<ModelUpdate>) {
    let created = shared(ChannelId::new(), repository, "Spawned", 1);
    // The agent's start, then its rename: each edge changes its record, as
    // an edge that changed nothing would skip the reconciliation.
    let mut agent = crate::agent_execution::Agent::fixture_placed_in(created.id);
    agent.spec.target.repository = repository.to_path_buf();
    let mut renamed = agent.clone();
    renamed.name = Some("worker".into());
    let agents_changed =
        |sequence: u64, agent: &crate::agent_execution::Agent| ModelUpdate::Changed {
            sequence: baseline.sequence + sequence,
            edit: ModelEdit::AgentsChanged,
            changes: EdgeChanges {
                identity: Some(baseline.identity),
                effects: EditEffects {
                    agents: vec![agent.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
        };
    let edges = vec![
        ModelUpdate::Changed {
            sequence: baseline.sequence + 1,
            edit: ModelEdit::CreateChannel {
                id: created.id,
                repository: repository.to_path_buf(),
                title: created.title.clone(),
                title_source: Default::default(),
                checkout: None,
            },
            changes: EdgeChanges {
                identity: Some(baseline.identity),
                effects: EditEffects {
                    channels: vec![created.clone()],
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        agents_changed(2, &agent),
        agents_changed(3, &renamed),
    ];
    (created.id, edges)
}

fn window_with_registry() -> (Cagents, WorkspaceModel, PathBuf) {
    let (mut app, _, repository) = app_with_project();
    let mut baseline = registry(vec![shared(ChannelId::new(), &repository, "First", 0)]);
    baseline.sequence = 100;
    assert!(app.install_workspace_model_snapshot(baseline.clone()));
    drop(app.reconcile_workspace_model());
    (app, baseline, repository)
}

/// Delivers `updates` as the observer's stream does when they queued
/// together: the first as the message, the rest waiting in the channel.
fn deliver_run(app: &mut Cagents, updates: Vec<ModelUpdate>) {
    let (sender, receiver) = async_channel::unbounded();
    app.workspace_model_rx = receiver;
    let mut updates = updates.into_iter();
    let first = updates.next().expect("a run has a first update");
    for update in updates {
        sender.send_blocking(update).unwrap();
    }
    drop(app.update(Message::WorkspaceModelArrived(
        super::super::ingress::Arrival::detached(first),
    )));
    assert!(
        app.workspace_model_rx.is_empty(),
        "the update drains its run"
    );
}

fn channel_ids(app: &Cagents) -> Vec<ChannelId> {
    app.durable
        .channels
        .iter()
        .map(|channel| channel.id)
        .collect()
}

#[test]
fn a_run_of_observed_edges_reconciles_once_and_ends_where_each_alone_would() {
    let titles = |app: &Cagents| {
        app.durable
            .channels
            .iter()
            .map(|channel| channel.title.clone())
            .collect::<Vec<_>>()
    };
    // Each edge alone: one complete reconciliation apiece.
    let (mut each, baseline, repository) = window_with_registry();
    let (created, edges) = spawn_burst(&baseline, &repository);
    let count = edges.len();
    let before = complete_reconciliations();
    for edge in edges {
        drop(each.update(Message::WorkspaceModelObserved(Box::new(edge))));
    }
    assert_eq!(complete_reconciliations() - before, count);
    assert!(channel_ids(&each).contains(&created));

    // The same edges as the run the observer stream delivers: one
    // reconciliation, after the last edge, and the same window.
    let (mut run, baseline, repository) = window_with_registry();
    let (created, edges) = spawn_burst(&baseline, &repository);
    let before = complete_reconciliations();
    deliver_run(&mut run, edges);
    assert_eq!(
        complete_reconciliations() - before,
        1,
        "a run reconciles once, after its last edge"
    );
    assert!(channel_ids(&run).contains(&created));
    assert_eq!(titles(&run), titles(&each));
    assert_eq!(run.workspace_model.sequence, each.workspace_model.sequence);
    assert!(
        run.observed_run.is_none(),
        "the run's account closes with it"
    );
}

#[test]
fn a_reconnection_in_a_run_meets_the_window_reconciled_and_leaves_nothing_owed() {
    let (mut app, baseline, repository) = window_with_registry();
    let (created, mut edges) = spawn_burst(&baseline, &repository);
    edges.truncate(1);
    // A reconnection's complete model reconciles inside its own handler. It
    // meets the window as the edge before it left it, reconciled, and its
    // own complete pass leaves the run nothing to do at its end.
    let mut connected = app.workspace_model.clone();
    connected.sequence = baseline.sequence + 1;
    connected
        .channels
        .push(shared(created, &repository, "Spawned", 1));
    edges.push(ModelUpdate::ConnectedClosed {
        proof: None,
        model: connected,
        closed: Vec::new(),
    });
    let before = complete_reconciliations();
    deliver_run(&mut app, edges);
    assert_eq!(
        complete_reconciliations() - before,
        2,
        "the edge's owed pass, then the reconnection's own, and none after"
    );
    assert!(channel_ids(&app).contains(&created));
}

#[test]
fn a_run_applies_its_edges_in_the_order_they_were_sent() {
    let edges = |baseline: &WorkspaceModel, repository: &Path, id: ChannelId| {
        let created = shared(id, repository, "Spawned", 1);
        let retitled = |sequence: u64, title: &str| ModelUpdate::Changed {
            sequence: baseline.sequence + sequence,
            edit: ModelEdit::RetitleChannel {
                id,
                title: title.into(),
            },
            changes: EdgeChanges {
                identity: Some(baseline.identity),
                effects: EditEffects {
                    channels: vec![ModelChannel {
                        title: title.into(),
                        ..created.clone()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        vec![
            ModelUpdate::Changed {
                sequence: baseline.sequence + 1,
                edit: ModelEdit::CreateChannel {
                    id,
                    repository: repository.to_path_buf(),
                    title: created.title.clone(),
                    title_source: Default::default(),
                    checkout: None,
                },
                changes: EdgeChanges {
                    identity: Some(baseline.identity),
                    effects: EditEffects {
                        channels: vec![created.clone()],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            retitled(2, "Parser cache"),
            ModelUpdate::Changed {
                sequence: baseline.sequence + 3,
                edit: ModelEdit::AgentsChanged,
                changes: EdgeChanges {
                    identity: Some(baseline.identity),
                    ..Default::default()
                },
            },
            retitled(4, "Parser cache work"),
        ]
    };
    let title = |app: &Cagents, id: ChannelId| {
        app.durable
            .channels
            .iter()
            .find(|channel| channel.id == id)
            .map(|channel| channel.title.clone())
    };
    let id = ChannelId::new();
    let (mut each, baseline, repository) = window_with_registry();
    for edge in edges(&baseline, &repository, id) {
        drop(each.update(Message::WorkspaceModelObserved(Box::new(edge))));
    }
    let (mut run, baseline, repository) = window_with_registry();
    deliver_run(&mut run, edges(&baseline, &repository, id));
    assert_eq!(title(&run, id).as_deref(), Some("Parser cache work"));
    assert_eq!(title(&run, id), title(&each, id));
    assert_eq!(run.workspace_model.sequence, baseline.sequence + 4);
    assert_eq!(run.workspace_model.sequence, each.workspace_model.sequence);
}

#[test]
fn an_update_of_another_kind_meets_the_window_reconciled_after_the_edges_before_it() {
    let (mut app, baseline, repository) = window_with_registry();
    let (created, mut edges) = spawn_burst(&baseline, &repository);
    let last = edges.pop().unwrap();
    let requests = intercept_publishes(&mut app);
    assert!(app.publish_picked_project(
        repository.clone(),
        "repo".into(),
        ProjectKind::Git,
        Some(project_close_at(baseline.identity, baseline.sequence)),
        None,
    ));
    let reopen = requests.try_recv_request().unwrap().reopen.unwrap();
    // A failed reopen reconciles nothing itself; one at a time, it would
    // follow the edges' own reconciliation.
    edges.push(ModelUpdate::ReopenFailed {
        reopen,
        registry: Some(baseline.identity),
        repository: repository.clone(),
        error: "refused".into(),
    });
    edges.push(last);
    let before = complete_reconciliations();
    deliver_run(&mut app, edges);
    assert_eq!(
        complete_reconciliations() - before,
        2,
        "the edges before it share one reconciliation, the edge after it another"
    );
    assert!(channel_ids(&app).contains(&created));
}

#[test]
fn agent_labels_share_the_reconciliation_of_the_edges_they_precede() {
    let (mut app, baseline, repository) = window_with_registry();
    let (created, mut edges) = spawn_burst(&baseline, &repository);
    let agent = crate::model::AgentId::new();
    edges.insert(
        0,
        ModelUpdate::AgentLabels(vec![(agent, "Tighten the parser cache".into())]),
    );
    let before = complete_reconciliations();
    deliver_run(&mut app, edges);
    assert_eq!(complete_reconciliations() - before, 1);
    assert!(channel_ids(&app).contains(&created));
    assert_eq!(
        app.chrome_ui.agent_labels.get(&agent).map(String::as_str),
        Some("Tighten the parser cache")
    );
}

/// One observer edge, as the real observer delivers it with its change set.
fn changed_edge(
    identity: uuid::Uuid,
    sequence: u64,
    edit: ModelEdit,
    effects: EditEffects,
    views: Vec<crate::workspace_model::views::View>,
) -> ModelUpdate {
    ModelUpdate::Changed {
        sequence,
        edit,
        changes: EdgeChanges {
            identity: Some(identity),
            views: ViewChanges {
                sequence,
                views,
                ..Default::default()
            },
            effects,
        },
    }
}

/// Applies `update` and answers whether it ran a complete reconciliation.
fn reconciles(app: &mut Cagents, update: ModelUpdate) -> bool {
    let before = complete_reconciliations();
    drop(app.apply_workspace_model_update(update));
    complete_reconciliations() != before
}

#[test]
fn unchanged_edges_reconcile_only_when_the_worktree_topology_changes() {
    let (mut app, baseline, repository) = window_with_registry();
    let edge = |offset| {
        changed_edge(
            baseline.identity,
            baseline.sequence + offset,
            ModelEdit::AgentsChanged,
            EditEffects::default(),
            vec![],
        )
    };
    let revision = app.shared_views.reconciled_topology;
    app.sidebar_model.projects[0].name = "Renamed project".into();
    assert!(!reconciles(&mut app, edge(1)));
    assert_eq!(app.shared_views.reconciled_topology, revision);

    // The roots themselves did not change, but their scope authority did.
    app.sidebar_model.projects[0].repository = repository.with_extension("other");
    assert!(reconciles(&mut app, edge(2)));
    assert_ne!(app.shared_views.reconciled_topology, revision);
}

/// A copy of an edge this window already installed, such as the observer's
/// echo of its own receipt, changes no row and no view, so it skips the
/// complete reconciliation. Each kind an agent start produces is covered, and
/// the reconcile oracle checks every skip against a complete reconciliation.
#[test]
fn an_edge_that_changes_nothing_skips_the_complete_reconciliation() {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Change, Pane, Scope, View},
    };
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let mut row = local(channel, project, "Work", 1);
    row.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(row);
    app.workspace_model = registry(vec![shared(channel, &repository, "Work", 1)]).into();
    app.workspace_model.views.push(View::empty(channel));
    let identity = app.workspace_model.identity;
    let scope = Scope::Channel(channel);
    let pane = Pane {
        id: crate::model::CardId::new(),
        title: "docs".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: None,
        kind: crate::model::CardKind::Browser(crate::model::BrowserSession {
            id: crate::model::BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    };
    let revised = |before, after| EditEffects {
        views: vec![ViewRevision {
            scope: scope.clone(),
            before: Some(before),
            after: Some(after),
        }],
        ..Default::default()
    };
    let inserted = View {
        scope: scope.clone(),
        revision: 5,
        panes: vec![pane.clone()],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    };
    let insert = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 0,
        operation: uuid::Uuid::new_v4(),
        change: Change::Insert {
            pane: pane.clone(),
            before: None,
        },
    };
    let mut agent = crate::agent_execution::Agent::fixture_placed_in(channel);
    agent.spec.target.repository = repository.clone();
    let agents = || EditEffects {
        agents: vec![agent.clone()],
        ..Default::default()
    };
    let mut renamed = agent.clone();
    renamed.name = Some("worker".into());
    let other = ChannelId::new();
    let seed = ModelEdit::SeedView {
        scope: Scope::Channel(other),
        panes: vec![],
        closed: vec![],
    };
    let seeded = View::empty(other);
    let seed_effects = || EditEffects {
        views: vec![ViewRevision {
            scope: Scope::Channel(other),
            before: None,
            after: Some(seeded.revision),
        }],
        ..Default::default()
    };
    let retitle = ModelEdit::RetitleChannel {
        id: channel,
        title: "Work".into(),
    };
    let titled = || EditEffects {
        channels: vec![shared(channel, &repository, "Work", 1)],
        ..Default::default()
    };
    // (kind, first delivery, its echo)
    let cases = [
        (
            "ChangeView.Insert",
            changed_edge(
                identity,
                10,
                insert.clone(),
                revised(0, 5),
                vec![inserted.clone()],
            ),
            changed_edge(identity, 10, insert, revised(0, 5), vec![inserted.clone()]),
        ),
        (
            "AgentsChanged",
            changed_edge(identity, 11, ModelEdit::AgentsChanged, agents(), vec![]),
            changed_edge(identity, 11, ModelEdit::AgentsChanged, agents(), vec![]),
        ),
        (
            "AgentsChanged, a later edge repeating the record",
            changed_edge(
                identity,
                12,
                ModelEdit::AgentsChanged,
                EditEffects {
                    agents: vec![renamed.clone()],
                    ..Default::default()
                },
                vec![],
            ),
            changed_edge(
                identity,
                13,
                ModelEdit::AgentsChanged,
                EditEffects {
                    agents: vec![renamed],
                    ..Default::default()
                },
                vec![],
            ),
        ),
        (
            "SeedView",
            changed_edge(
                identity,
                14,
                seed.clone(),
                seed_effects(),
                vec![seeded.clone()],
            ),
            changed_edge(identity, 14, seed, seed_effects(), vec![seeded]),
        ),
        (
            "RetitleChannel to the held title",
            changed_edge(identity, 15, retitle.clone(), titled(), vec![]),
            changed_edge(identity, 16, retitle, titled(), vec![]),
        ),
    ];
    for (kind, first, echo) in cases {
        if !kind.starts_with("RetitleChannel") {
            assert!(reconciles(&mut app, first), "{kind}: a change reconciles");
        } else {
            drop(app.apply_workspace_model_update(first));
        }
        let before = complete_reconciliations();
        let (_, projected) = app.apply_workspace_model_update_effect(echo);
        assert_eq!(
            complete_reconciliations(),
            before,
            "{kind}: an edge that changes nothing skips the reconciliation"
        );
        assert!(!projected, "{kind}: and the projection after it");
    }
    // Work only a complete reconciliation finishes is not skipped, even for
    // an edge that changed nothing.
    app.pending_repository_reconciliation
        .push(repository.clone());
    assert!(reconciles(
        &mut app,
        changed_edge(
            identity,
            17,
            ModelEdit::AgentsChanged,
            EditEffects::default(),
            vec![]
        ),
    ));
    assert!(app.pending_repository_reconciliation.is_empty());
    // Nor is a worktree discovered since the last reconciliation, which
    // decides where a card in it belongs.
    app.known_worktree_roots
        .insert(repository.join(".worktrees/feature"));
    assert!(reconciles(
        &mut app,
        changed_edge(
            identity,
            18,
            ModelEdit::AgentsChanged,
            EditEffects::default(),
            vec![]
        ),
    ));
    assert!(!reconciles(
        &mut app,
        changed_edge(
            identity,
            19,
            ModelEdit::AgentsChanged,
            EditEffects::default(),
            vec![]
        ),
    ));
    // An edge older than the last complete snapshot, holding a view revision
    // the window already passed, changes nothing either. (The snapshot
    // sequence is set by hand: only the fence matters here.)
    app.shared_views.snapshot_sequence = 40;
    let stale = View {
        scope: scope.clone(),
        revision: 3,
        panes: vec![],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    };
    assert!(!reconciles(
        &mut app,
        changed_edge(
            identity,
            20,
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: 0,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane.id },
            },
            revised(2, 3),
            vec![stale],
        ),
    ));
    assert_eq!(
        app.workspace_model
            .views
            .iter()
            .find(|view| view.scope == scope),
        Some(&inserted)
    );
    // An edge whose kind settles a lifecycle intent still reconciles when it
    // is older than the snapshot and carries no row.
    for (sequence, edit) in [
        (21, ModelEdit::DeleteChannel { id: other }),
        (
            22,
            ModelEdit::CloseProject {
                repository: repository.join("elsewhere"),
            },
        ),
    ] {
        assert!(
            reconciles(
                &mut app,
                changed_edge(identity, sequence, edit, EditEffects::default(), vec![]),
            ),
            "a stale lifecycle edge reconciles"
        );
    }
    // A newer view still reconciles.
    let removed = View {
        scope: scope.clone(),
        revision: 50,
        panes: vec![],
        retired: vec![pane.id],
        chat_pane_successions: Vec::new(),
    };
    assert!(reconciles(
        &mut app,
        changed_edge(
            identity,
            50,
            ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: 5,
                operation: uuid::Uuid::new_v4(),
                change: Change::Remove { id: pane.id },
            },
            EditEffects {
                closed: vec![pane.id],
                ..revised(5, 50)
            },
            vec![removed],
        ),
    ));
}

/// A window holding a name for `channel` until its pane arrives, which has
/// reconciled the edge that brought the pane, and that edge to deliver again.
fn window_holding_a_channel_name() -> (Cagents, ChannelId, ModelUpdate) {
    use crate::workspace_model::{
        delta::ViewRevision,
        views::{Change, Pane, Scope, View},
    };
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let mut row = local(channel, project, "", 1);
    row.shared = true;
    row.cards = vec![app.durable.cards[0].id];
    row.focused = row.cards.first().copied();
    Arc::make_mut(&mut app.durable).channels.push(row);
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    app.workspace_model = registry(vec![shared(channel, &repository, "", 1)]).into();
    app.workspace_model.views.push(View::empty(channel));
    let identity = app.workspace_model.identity;
    let scope = Scope::Channel(channel);
    // The window's chat, whose pane header and window title take the
    // channel's name.
    let session = crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: crate::model::TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe: crate::model::LaunchRecipe {
                unset_environment: Default::default(),
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: PathBuf::from("/tmp"),
                environment: Default::default(),
            },
            // Begun, so the name its channel took from it is its own.
            session_id: Some("0197a1f2-0000-7000-8000-000000000001".into()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
    };
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards[0].title = session.launch.provider.chat_title().into();
    durable.cards[0].kind = crate::model::CardKind::Chat(session);
    let card = &durable.cards[0];
    // Already shared, as the pane the edge carries.
    app.shared_views.attached.insert(card.id);
    let pane = Pane {
        id: card.id,
        title: card.title.clone(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 1.0,
        scope: None,
        kind: card.kind.clone(),
    };
    let insert = changed_edge(
        identity,
        10,
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 0,
            operation: uuid::Uuid::nil(),
            change: Change::Insert {
                pane: pane.clone(),
                before: None,
            },
        },
        EditEffects {
            views: vec![ViewRevision {
                scope: scope.clone(),
                before: Some(0),
                after: Some(5),
            }],
            ..Default::default()
        },
        vec![View {
            scope,
            revision: 5,
            panes: vec![pane],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        }],
    );
    assert!(reconciles(&mut app, insert.clone()));
    app.remember_channel_name(
        channel,
        "Parser cache".into(),
        crate::model::ChannelTitleSource::Provider,
    );
    (app, channel, insert)
}

fn channel_title(app: &Cagents, channel: ChannelId) -> Option<&str> {
    app.durable
        .channels
        .iter()
        .find(|held| held.id == channel)
        .map(|held| held.title.as_str())
}

/// The naming stage a complete reconciliation ends with also runs for an edge
/// that skips it: a name held until its channel's pane arrived is applied, and
/// the edge declares the chrome projection the new name needs. Declaring none
/// would leave the derived state stale, which the projection oracle reports.
#[test]
fn a_skipped_edge_applies_a_held_channel_name_and_projects_its_chrome() {
    let (mut app, channel, echo) = window_holding_a_channel_name();
    // Derived state current before the edge, so only what it leaves shows.
    drop(app.project_workspace(false));
    let before = complete_reconciliations();
    let (_, projection) = app.apply_workspace_model_updates(vec![echo]);
    assert_eq!(complete_reconciliations(), before, "the echo skips");
    assert_eq!(channel_title(&app, channel), Some("Parser cache"));
    assert_eq!(projection, Projection::Chrome);
    let skipped = super::projection_oracle::Snapshot::capture(&app);
    drop(app.project_workspace(false));
    let projected = super::projection_oracle::Snapshot::capture(&app);
    assert!(
        !skipped.differences(&projected).is_empty(),
        "the new name is stale until projected"
    );
    // Through an update, the projection oracle checks the chrome projection
    // the edge declares.
    let (mut app, channel, echo) = window_holding_a_channel_name();
    let before = complete_reconciliations();
    drop(app.update(Message::WorkspaceModelObserved(Box::new(echo))));
    assert_eq!(complete_reconciliations(), before, "the echo skips");
    assert_eq!(channel_title(&app, channel), Some("Parser cache"));
}

/// A channel named in window A, emptied by a move, and then given back its
/// automatic name in window B retires when A leaves it (#3403). A's rename
/// protects the name only until the registry answers it: before the receipt,
/// a model from before the rename must not make A forget it; after it, a
/// clear from B is the registry's word, as it would be had A cleared it.
#[test]
fn a_name_cleared_in_another_window_lets_the_emptied_channel_retire() {
    use super::super::chrome_ui::Action as Chrome;
    use crate::model::ChannelTitleSource;
    use crate::workspace_model::views::View;

    let (mut a, project, repository) = app_with_project();
    let (mut b, _, _) = app_with_project();
    let channel = ChannelId::new();
    for window in [&mut a, &mut b] {
        let mut source = local(channel, project, "", 1);
        source.shared = true;
        Arc::make_mut(&mut window.durable).channels.push(source);
        window.channel_ui.sweep = super::super::channel_ui::Sweep::Done;
    }
    let mut model = registry(vec![shared(channel, &repository, "", 1)]);
    let a_requests = intercept_publishes(&mut a);
    let b_requests = intercept_publishes(&mut b);
    // Hands each edit a window published to the registry, then the
    // registry's model to `window`, with the channel's last pane moved out.
    let deliver = |model: &WorkspaceModel, window: &mut Cagents| {
        window.workspace_model = model.clone().into();
        window.workspace_model.views.push(View::empty(channel));
        drop(window.absorb_channel_title(channel).unwrap());
    };
    // The registry applies what `window` published, and answers its renames.
    let publish =
        |model: &mut WorkspaceModel, requests: &TestModelRequests, window: &mut Cagents| {
            for edit in drain(requests) {
                let rename = matches!(edit, ModelEdit::RetitleChannel { .. });
                let (receipt, _) = commit(model, edit);
                if rename {
                    drop(window.apply_workspace_model_update(receipt));
                }
            }
        };

    // A names the channel.
    drop(a.update_chrome(Chrome::RenameChannel(channel)));
    drop(a.update_chrome(Chrome::RenameChanged("Named here".into())));
    drop(a.update_chrome(Chrome::RenameSubmit));
    assert!(a.channel_is_named(channel));
    // A model the registry sent before the rename arrives first.
    deliver(&model.clone(), &mut a);
    assert!(
        a.channel_is_named(channel),
        "a model from before the rename does not undo it"
    );
    // The registry applies the rename, refusing any automatic name the
    // stale model had A offer, and answers it.
    publish(&mut model, &a_requests, &mut a);
    assert_eq!(model.channels[0].title, "Named here");
    assert_eq!(model.channels[0].title_source, ChannelTitleSource::Manual);
    deliver(&model, &mut a);
    deliver(&model, &mut b);
    assert!(a.channel_is_named(channel), "the registry holds the name");
    assert!(b.channel_is_named(channel));

    // B gives the channel back its automatic name from its sidebar.
    drop(b.update_chrome(Chrome::RenameChannel(channel)));
    drop(b.update_chrome(Chrome::RenameChanged(String::new())));
    drop(b.update_chrome(Chrome::RenameSubmit));
    publish(&mut model, &b_requests, &mut b);
    assert!(model.channels[0].title.is_empty());
    deliver(&model, &mut a);
    assert!(a.durable.channels[0].title.is_empty());
    assert!(!a.channel_is_named(channel), "A takes B's clear");

    drain(&a_requests);
    a.retire_left_channel(Some(channel));
    assert!(
        drain(&a_requests).iter().any(|edit| matches!(
            edit,
            ModelEdit::RetireUnnamedChannel { home, .. } if home.channel == channel
        )),
        "leaving the emptied, unnamed channel retires it"
    );
}

/// The rename's receipt ends the wait even when another window cleared the
/// name first, so that no model ever showed this window its rename (#3403):
/// the channel is left unnamed, and the older receipt does not bring the
/// name back.
#[test]
fn a_rename_cleared_in_another_window_first_ends_its_wait_at_the_receipt() {
    use super::super::chrome_ui::Action as Chrome;
    use crate::workspace_model::views::View;

    let (mut a, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let mut source = local(channel, project, "", 1);
    source.shared = true;
    Arc::make_mut(&mut a.durable).channels.push(source);
    a.channel_ui.sweep = super::super::channel_ui::Sweep::Done;
    let mut model = registry(vec![shared(channel, &repository, "", 1)]);
    let requests = intercept_publishes(&mut a);

    drop(a.update_chrome(Chrome::RenameChannel(channel)));
    drop(a.update_chrome(Chrome::RenameChanged("Named here".into())));
    drop(a.update_chrome(Chrome::RenameSubmit));
    let rename = drain(&requests)
        .into_iter()
        .find(|edit| matches!(edit, ModelEdit::RetitleChannel { .. }))
        .expect("the rename is published");
    model.sequence += 1;
    let renamed = model.sequence;
    retitle(&mut model, &rename);
    let held = model.clone();
    // Another window clears the name before the registry sends a model.
    let clear = ModelEdit::RetitleChannel {
        id: channel,
        title: String::new(),
    };
    model.sequence += 1;
    let cleared = model.sequence;
    retitle(&mut model, &clear);

    a.workspace_model = model.clone().into();
    a.workspace_model.views.push(View::empty(channel));
    a.shared_views.snapshot_sequence = cleared;
    drop(a.absorb_channel_title(channel).unwrap());
    assert!(a.durable.channels[0].title.is_empty());
    assert!(
        a.channel_is_named(channel),
        "a model without the rename may predate it"
    );

    drop(a.apply_workspace_model_update(ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: held.identity,
            sequence: renamed,
            effects: EditEffects {
                channels: held.channels.clone(),
                ..Default::default()
            },
        },
        edit: rename,
        views: Default::default(),
    }));
    assert!(!a.channel_is_named(channel), "the receipt ends the wait");
    assert!(
        a.durable.channels[0].title.is_empty(),
        "the older receipt does not restore the cleared name"
    );
}

/// Has `app` rename `channel` to `title` from its sidebar; an empty title
/// gives the channel back its automatic name.
fn rename_channel(app: &mut Cagents, channel: ChannelId, title: &str) {
    use super::super::chrome_ui::Action as Chrome;
    drop(app.update_chrome(Chrome::RenameChannel(channel)));
    drop(app.update_chrome(Chrome::RenameChanged(title.into())));
    drop(app.update_chrome(Chrome::RenameSubmit));
}

/// A window holding `channel`, shared and unnamed, with the registry it
/// joined and the queue its publishes go to.
fn window_with_unnamed_channel() -> (Cagents, ChannelId, WorkspaceModel, TestModelRequests) {
    let (mut app, project, repository) = app_with_project();
    let channel = ChannelId::new();
    let mut source = local(channel, project, "", 1);
    source.shared = true;
    Arc::make_mut(&mut app.durable).channels.push(source);
    app.channel_ui.sweep = super::super::channel_ui::Sweep::Done;
    let model = registry(vec![shared(channel, &repository, "", 1)]);
    app.workspace_model = model.clone().into();
    let requests = intercept_publishes(&mut app);
    (app, channel, model, requests)
}

/// The registry applying `edit` to `model`: the receipt it answers the
/// window that sent it, and the edge every window's observer delivers.
fn commit(model: &mut WorkspaceModel, edit: ModelEdit) -> (ModelUpdate, ModelUpdate) {
    model.sequence += 1;
    let sequence = model.sequence;
    retitle(model, &edit);
    let effects = EditEffects {
        channels: model.channels.clone(),
        ..Default::default()
    };
    let receipt = ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: model.identity,
            sequence,
            effects: effects.clone(),
        },
        edit: edit.clone(),
        views: Default::default(),
    };
    (
        receipt,
        changed_edge(model.identity, sequence, edit, effects, Vec::new()),
    )
}

/// The changes of name `requests` holds, in the order the window made them.
fn renames(requests: &TestModelRequests) -> Vec<ModelEdit> {
    drain(requests)
        .into_iter()
        .filter(|edit| matches!(edit, ModelEdit::RetitleChannel { .. }))
        .collect()
}

/// A window names a channel, clears the name, and gives it the same name
/// again before the registry answers any of the three (#4330). Neither the
/// first rename's receipt nor an edge showing it is the second's answer, for
/// all that they carry the same name: the registry then holds the clear, and
/// the channel still counts as named until the second rename is answered.
/// The receipts and the observer's edges travel separately, so either may
/// come first.
#[test]
fn an_earlier_rename_to_the_same_name_does_not_end_a_later_ones_wait() {
    for edges_first in [false, true] {
        let (mut app, channel, mut model, requests) = window_with_unnamed_channel();
        rename_channel(&mut app, channel, "Roadmap");
        rename_channel(&mut app, channel, "");
        rename_channel(&mut app, channel, "Roadmap");
        let sent: [ModelEdit; 3] = renames(&requests)
            .try_into()
            .expect("three changes of name");
        assert!(app.channel_is_named(channel));

        let [
            (first, first_edge),
            (clear, clear_edge),
            (second, second_edge),
        ] = sent.map(|edit| commit(&mut model, edit));
        let answered = if edges_first {
            [first_edge, clear_edge, first, clear]
        } else {
            [first, clear, first_edge, clear_edge]
        };
        for update in answered {
            drop(app.apply_workspace_model_update(update));
        }
        assert_eq!(
            channel_title(&app, channel),
            Some(""),
            "the registry holds no name between the two renames: {edges_first}"
        );
        assert!(
            app.channel_is_named(channel),
            "the second rename is still on its way: {edges_first}"
        );

        drop(app.apply_workspace_model_update(second));
        drop(app.apply_workspace_model_update(second_edge));
        assert_eq!(channel_title(&app, channel), Some("Roadmap"));
        assert!(app.channel_is_named(channel));
        // From here the registry's title decides: another window's clear
        // leaves the channel unnamed.
        let (_, cleared) = commit(
            &mut model,
            ModelEdit::RetitleChannel {
                id: channel,
                title: String::new(),
            },
        );
        drop(app.apply_workspace_model_update(cleared));
        assert_eq!(channel_title(&app, channel), Some(""));
        assert!(
            !app.channel_is_named(channel),
            "the second rename's receipt ended the wait: {edges_first}"
        );
    }
}

/// A receipt from a registry the window has since left still answers the
/// rename it was sent for (#4330). Nothing else will, so without it the
/// channel would count as named for as long as the window lived, whatever
/// the registry it joined holds.
#[test]
fn a_receipt_from_a_registry_the_window_left_ends_the_renames_wait() {
    let (mut app, channel, model, requests) = window_with_unnamed_channel();
    rename_channel(&mut app, channel, "Roadmap");
    let [rename]: [ModelEdit; 1] = renames(&requests).try_into().expect("one rename");
    let mut left = model;
    left.identity = uuid::Uuid::new_v4();
    let (receipt, _) = commit(&mut left, rename);
    drop(app.apply_workspace_model_update(receipt));
    assert_eq!(
        channel_title(&app, channel),
        Some("Roadmap"),
        "another registry's rows are not this one's"
    );
    // The registry the window is in never took the rename.
    drop(app.absorb_channel_title(channel).unwrap());
    assert_eq!(channel_title(&app, channel), Some(""));
    assert!(!app.channel_is_named(channel));
}

/// A rename the registry refuses has no receipt, so its refusal ends the
/// wait (#4330): the channel goes back to the title the registry holds, an
/// unnamed one may retire again, and the window says the rename failed. A
/// later change of name still on its way keeps its own wait and the title it
/// gave.
#[test]
fn a_refused_rename_gives_the_channel_back_the_registrys_title() {
    let refusal = |channel| ModelUpdate::RetitleRefused {
        channel,
        error: "Fixture registry refused the name".into(),
    };
    let notice = Some(
        TransientNotice::warning(Raised::Asked, "Could not change the channel's name")
            .with_details("Fixture registry refused the name"),
    );
    let (mut app, channel, _, _requests) = window_with_unnamed_channel();
    rename_channel(&mut app, channel, "Roadmap");
    assert!(app.channel_is_named(channel));
    drop(app.apply_workspace_model_update(refusal(channel)));
    assert_eq!(channel_title(&app, channel), Some(""));
    assert!(!app.channel_is_named(channel));
    assert_eq!(app.status, notice);

    let (mut app, channel, _, _requests) = window_with_unnamed_channel();
    rename_channel(&mut app, channel, "Roadmap");
    rename_channel(&mut app, channel, "Parser cache");
    drop(app.apply_workspace_model_update(refusal(channel)));
    assert_eq!(channel_title(&app, channel), Some("Parser cache"));
    assert!(app.channel_is_named(channel));
    assert_eq!(app.status, notice);

    // A refused return to the automatic name leaves the name the registry
    // still holds.
    let (mut app, channel, mut model, requests) = window_with_unnamed_channel();
    rename_channel(&mut app, channel, "Roadmap");
    let [rename]: [ModelEdit; 1] = renames(&requests).try_into().expect("one rename");
    let (receipt, _) = commit(&mut model, rename);
    drop(app.apply_workspace_model_update(receipt));
    rename_channel(&mut app, channel, "");
    assert_eq!(channel_title(&app, channel), Some(""));
    assert!(!app.channel_is_named(channel));
    drop(app.apply_workspace_model_update(refusal(channel)));
    assert_eq!(channel_title(&app, channel), Some("Roadmap"));
    assert!(app.channel_is_named(channel));
}

/// The publisher tells the window of a rename the registry refused, with the
/// registry's reason. It is the rename's only answer.
#[test]
fn a_refused_rename_is_reported_to_the_window() {
    let channel = ChannelId::new();
    let rename = ModelEdit::RetitleChannel {
        id: channel,
        title: "Roadmap".into(),
    };
    let expected = rename.clone();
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
                ProtocolErrorCode::InvalidRequest,
                "Fixture registry refused the name",
                false,
            )),
        );
    });
    let (requests, receiver) = async_channel::unbounded();
    requests.try_send(rename.into()).unwrap();
    drop(requests);
    let mut pending = None;
    let (updates, received) = async_channel::unbounded();
    let _ = publish_with_client(&updates, &receiver, &mut pending, &mut client);
    drop(client);
    server.join().unwrap();
    assert!(pending.is_none(), "a refusal is not retried");
    assert!(matches!(
        received.try_recv().unwrap(),
        ModelUpdate::RetitleRefused { channel: refused, error }
            if refused == channel && error == "Fixture registry refused the name"
    ));
    assert!(
        received.try_recv().is_err(),
        "the refusal is the one answer"
    );
}

/// A rename that could not be queued for the registry has no answer to wait
/// for (#4330), so the registry's title still says whether the channel is
/// named. Nor will an earlier rename be answered, once the queue is gone.
#[test]
fn a_rename_that_was_never_queued_leaves_the_registrys_title_deciding() {
    for earlier in [false, true] {
        let (mut app, channel, _, requests) = window_with_unnamed_channel();
        if earlier {
            rename_channel(&mut app, channel, "Parser cache");
        }
        // The publisher is gone, as when its thread could not start.
        drop(requests);
        rename_channel(&mut app, channel, "Roadmap");
        assert_eq!(channel_title(&app, channel), Some("Roadmap"));
        drop(app.absorb_channel_title(channel).unwrap());
        assert_eq!(channel_title(&app, channel), Some(""));
        assert!(!app.channel_is_named(channel), "{earlier}");
    }
}

/// A window with these projects in its sidebar, in this order, and a registry
/// that holds them, nobody having arranged them.
fn app_with_projects(names: &[&str]) -> (Cagents, Vec<ProjectId>, WorkspaceModel) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let mut model = registry(Vec::new());
    model.sequence = 10;
    let mut ids = Vec::new();
    for (ordinal, name) in names.iter().enumerate() {
        let id = ProjectId::new();
        let repository = PathBuf::from(format!("/repositories/{name}/.git"));
        app.sidebar_model.projects.push(SidebarProject::new(
            id,
            RepositoryId::new(),
            (*name).into(),
            repository.clone(),
            Vec::new(),
            Vec::new(),
        ));
        model.projects.push(ModelProject {
            repository,
            name: (*name).into(),
            kind: ProjectKind::Git,
            ordinal: ordinal as u32,
        });
        ids.push(id);
    }
    (app, ids, model)
}

fn sidebar_names(app: &Cagents) -> Vec<String> {
    app.sidebar_model
        .projects
        .iter()
        .map(|project| project.name.clone())
        .collect()
}

fn order_of(names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|name| PathBuf::from(format!("/repositories/{name}/.git")))
        .collect()
}

/// #4450: a device window, or a second window, showed the device's projects
/// sorted by path (uppercase first) instead of in the order the device's own
/// window arranged, because that order lived only in that window.
#[test]
fn every_window_lists_projects_in_the_order_the_registry_shares() {
    let (mut app, ids, mut model) = app_with_projects(&[
        "repositories",
        "AIEvalSuite",
        "bitlearn",
        "redact",
        "cleanrl",
    ]);
    // Arranged elsewhere: this window never saw the arrangement.
    model.project_order = order_of(&["redact", "cleanrl", "bitlearn"]);
    assert!(app.install_workspace_model_snapshot(model));
    drop(app.reconcile_workspace_model());
    assert_eq!(
        sidebar_names(&app),
        [
            "redact",
            "cleanrl",
            "bitlearn",
            "AIEvalSuite",
            "repositories"
        ],
        "the arranged projects first, then the rest by path"
    );
    let shown: Vec<_> = app.sidebar_model.projects.iter().map(|p| p.id).collect();
    assert_eq!(
        app.durable.project_order,
        shown[..3],
        "the window opens in the shared order before the daemon answers, and keeps \
         listing the rest by path"
    );
    assert_eq!(shown.len(), ids.len());
}

#[test]
fn a_partial_project_order_keeps_first_ranks_and_the_settled_sidebar_revision() {
    let (mut app, _, mut model) = app_with_projects(&[
        "work", "storage", "shell", "render", "perf", "packages", "mobile", "infra", "host",
        "github", "git", "fixtures", "editor", "docs", "cli", "chat", "browser", "agents",
    ]);
    model.project_order = order_of(&["infra", "absent", "chat", "infra", "browser"]);
    let shown: Vec<_> = model
        .projects_in_order()
        .iter()
        .map(|project| project.name.clone())
        .collect();
    assert!(app.install_workspace_model_snapshot(model));
    assert!(app.order_sidebar_projects());
    assert_eq!(sidebar_names(&app), shown);
    assert_eq!(
        app.durable.project_order,
        app.sidebar_model
            .projects
            .iter()
            .take(3)
            .map(|project| project.id)
            .collect::<Vec<_>>()
    );

    let revision = sidebar::SharedRevisioned::revision(&app.sidebar_model.projects);
    let durable = Arc::clone(&app.durable);
    assert!(!app.order_sidebar_projects());
    assert_eq!(
        sidebar::SharedRevisioned::revision(&app.sidebar_model.projects),
        revision
    );
    assert!(Arc::ptr_eq(&app.durable, &durable));
}

/// A first move arranges the order the list draws, so an unavailable
/// project keeps its place in it rather than falling last everywhere (#6523).
#[test]
fn a_first_move_keeps_an_unavailable_project_where_it_is_drawn() {
    let (mut app, ids, model) = app_with_projects(&["alpha", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model));
    drop(app.reconcile_workspace_model());
    app.sidebar_model
        .unavailable_projects
        .push(crate::sidebar::UnavailableProject {
            name: "beta".into(),
            repository: order_of(&["beta"]).remove(0),
            reason: "No folder found".into(),
            reloading: false,
        });
    let drawn = app.sidebar_model.listed_repositories();
    assert!(drawn.contains(&order_of(&["beta"]).remove(0)));
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[1],
        before: Some(ids[0]),
    })));
    assert_eq!(
        drain(&published),
        [ModelEdit::ReorderProjects {
            source: order_of(&["gamma"]).remove(0),
            before: Some(order_of(&["alpha"]).remove(0)),
            fallback: drawn,
        }]
    );
}

#[test]
fn moving_a_project_shows_at_once_and_publishes_against_the_shared_order() {
    let (mut app, ids, model) = app_with_projects(&["alpha", "beta", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model));
    drop(app.reconcile_workspace_model());
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[2],
        before: Some(ids[0]),
    })));
    assert_eq!(sidebar_names(&app), ["gamma", "alpha", "beta"]);
    assert_eq!(
        drain(&published),
        [ModelEdit::ReorderProjects {
            source: order_of(&["gamma"]).remove(0),
            before: Some(order_of(&["alpha"]).remove(0)),
            fallback: order_of(&["alpha", "beta", "gamma"]),
        }]
    );
    // Another window moved beta to the top meanwhile; the registry's answer
    // is the order every window settles on.
    drop(app.apply_changed_edge(
        11,
        &ModelEdit::ReorderProjects {
            source: order_of(&["beta"]).remove(0),
            before: Some(order_of(&["gamma"]).remove(0)),
            fallback: Vec::new(),
        },
        EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                project_order: Some(order_of(&["beta", "gamma", "alpha"])),
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert_eq!(sidebar_names(&app), ["beta", "gamma", "alpha"]);
    // A close drops the project from the order without an order effect.
    drop(app.apply_changed_edge(
        12,
        &ModelEdit::CloseProject {
            repository: order_of(&["gamma"]).remove(0),
        },
        EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                removed_projects: order_of(&["gamma"]),
                ..Default::default()
            },
            ..Default::default()
        },
    ));
    assert_eq!(
        app.workspace_model.project_order,
        order_of(&["beta", "alpha"])
    );
}

#[test]
fn a_window_offers_the_order_it_arranged_once_and_only_while_none_is_shared() {
    let (mut app, ids, model) = app_with_projects(&["alpha", "beta", "gamma"]);
    Arc::make_mut(&mut app.durable).project_order = vec![ids[1], ids[2]];
    let published = intercept_publishes(&mut app);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    let edits = drain(&published);
    assert!(
        edits.contains(&ModelEdit::SeedProjectOrder {
            order: order_of(&["beta", "gamma"]),
        }),
        "{edits:?}"
    );
    drop(app.reconcile_workspace_model());
    assert!(
        !drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::SeedProjectOrder { .. })),
        "offered once per registry"
    );
    // A different registry, such as one started over, has not heard it.
    let mut replaced = model.clone();
    replaced.identity = uuid::Uuid::new_v4();
    assert!(app.install_workspace_model_snapshot(replaced));
    drop(app.reconcile_workspace_model());
    assert!(
        drain(&published).contains(&ModelEdit::SeedProjectOrder {
            order: order_of(&["beta", "gamma"]),
        }),
        "offered again to a new registry"
    );

    // A window joining an arranged registry adopts its order instead.
    let (mut app, ids, mut model) = app_with_projects(&["alpha", "beta", "gamma"]);
    Arc::make_mut(&mut app.durable).project_order = vec![ids[1], ids[2]];
    model.project_order = order_of(&["gamma", "alpha"]);
    let published = intercept_publishes(&mut app);
    assert!(app.install_workspace_model_snapshot(model));
    drop(app.reconcile_workspace_model());
    assert!(
        !drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::SeedProjectOrder { .. }))
    );
    assert_eq!(sidebar_names(&app), ["gamma", "alpha", "beta"]);
}

/// While the disk is full the status bar and a new terminal's pane say so, and
/// both stop once a change is saved.
#[test]
fn a_full_disk_is_said_until_a_change_is_saved() {
    let (mut app, ..) = app_with_projects(&["alpha"]);
    let terminal = CardId::new();
    Arc::make_mut(&mut app.durable)
        .pending_terminal_creations
        .insert(terminal);
    assert!(!app.waits_for_disk_space(terminal));
    drop(app.apply_workspace_model_update(ModelUpdate::DiskFull(true)));
    let notice = app.status.clone().expect("the status bar says it");
    assert!(
        notice.message.starts_with("The disk is full."),
        "{}",
        notice.message
    );
    assert!(app.notice_stands(NoticeKey::ChangesUnsaved));
    assert!(app.waits_for_disk_space(terminal));
    assert!(!app.waits_for_disk_space(CardId::new()));
    drop(app.apply_workspace_model_update(ModelUpdate::DiskFull(false)));
    assert!(!app.notice_stands(NoticeKey::ChangesUnsaved));
    assert!(!app.waits_for_disk_space(terminal));
}

/// Review of #4450: a move made over an arranged order must survive any
/// reconciliation before the registry answers, rather than bounce back to the
/// order the registry held before it.
#[test]
fn a_moved_project_stays_put_until_the_registry_answers_and_a_refusal_restores_it() {
    let (mut app, ids, mut model) = app_with_projects(&["alpha", "beta", "gamma"]);
    model.project_order = order_of(&["alpha", "beta", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[2],
        before: Some(ids[0]),
    })));
    assert_eq!(drain(&published).len(), 1);
    // An unrelated update reconciles the window before the answer arrives, and
    // a read taken before the registry applied the move doesn't undo it.
    drop(app.reconcile_workspace_model());
    assert_eq!(sidebar_names(&app), ["gamma", "alpha", "beta"]);
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model.clone())));
    assert_eq!(sidebar_names(&app), ["gamma", "alpha", "beta"]);

    // The registry refused the move: the window reports it and returns to the
    // registry's order instead of keeping a move nobody else has.
    drop(app.apply_workspace_model_update(ModelUpdate::NavigationFailed("refused".into())));
    drop(app.apply_workspace_model_update(ModelUpdate::ProjectMoveAnswered { refused: true }));
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
    assert_eq!(sidebar_names(&app), ["alpha", "beta", "gamma"]);
    let shown: Vec<_> = app.sidebar_model.projects.iter().map(|p| p.id).collect();
    assert_eq!(app.durable.project_order, shown);
}

/// Review of #4450: once the registry answers a move, its order is the one to
/// show again, and a refused move in a registry nobody arranged lists the
/// projects by path, as every other window does, rather than keeping a local
/// arrangement that would be carried over later.
#[test]
fn an_answered_move_hands_the_order_back_to_the_registry() {
    let (mut app, ids, model) = app_with_projects(&["alpha", "beta", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[2],
        before: Some(ids[0]),
    })));
    assert_eq!(drain(&published).len(), 1);
    drop(app.apply_workspace_model_update(ModelUpdate::ProjectMoveAnswered { refused: false }));
    let mut arranged = model.clone();
    arranged.project_order = order_of(&["beta", "gamma", "alpha"]);
    drop(app.apply_workspace_model_update(ModelUpdate::Read(arranged)));
    assert_eq!(sidebar_names(&app), ["beta", "gamma", "alpha"]);

    let (mut app, ids, model) = app_with_projects(&["alpha", "beta", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[2],
        before: Some(ids[0]),
    })));
    assert_eq!(drain(&published).len(), 1);
    drop(app.apply_workspace_model_update(ModelUpdate::ProjectMoveAnswered { refused: true }));
    drop(app.apply_workspace_model_update(ModelUpdate::Read(model)));
    assert_eq!(sidebar_names(&app), ["alpha", "beta", "gamma"]);
    assert!(app.durable.project_order.is_empty());
}

/// Review of #4450: the carry-over waits for an arranged project the registry
/// doesn't hold yet, rather than leave it out of the order for good.
#[test]
fn the_carried_over_order_waits_for_every_arranged_project() {
    let (mut app, ids, mut model) = app_with_projects(&["alpha", "beta", "gamma"]);
    Arc::make_mut(&mut app.durable).project_order = vec![ids[2], ids[0]];
    let held = model.projects.clone();
    model.projects.retain(|project| project.name != "gamma");
    let published = intercept_publishes(&mut app);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    assert!(
        !drain(&published)
            .iter()
            .any(|edit| matches!(edit, ModelEdit::SeedProjectOrder { .. })),
        "gamma is not in the registry yet"
    );
    model.projects = held;
    model.sequence += 1;
    assert!(app.install_workspace_model_snapshot(model));
    drop(app.reconcile_workspace_model());
    assert!(drain(&published).contains(&ModelEdit::SeedProjectOrder {
        order: order_of(&["gamma", "alpha"]),
    }));
}

/// Review of #4450: a read held back while this window's move was in flight
/// can carry another window's later move; once the move is answered, the
/// window shows it rather than its own order.
#[test]
fn a_later_move_read_during_a_move_in_flight_is_shown_once_it_is_answered() {
    let (mut app, ids, mut model) = app_with_projects(&["alpha", "beta", "gamma"]);
    model.project_order = order_of(&["alpha", "beta", "gamma"]);
    assert!(app.install_workspace_model_snapshot(model.clone()));
    drop(app.reconcile_workspace_model());
    let published = intercept_publishes(&mut app);
    drop(app.update(Message::Sidebar(SidebarAction::ReorderProject {
        project: ids[2],
        before: Some(ids[0]),
    })));
    assert_eq!(drain(&published).len(), 1);
    // The registry applied this move at 11 and another window's at 12; the
    // read arrives before the answer to this window's move.
    let mut later = model.clone();
    later.sequence = 12;
    later.project_order = order_of(&["beta", "gamma", "alpha"]);
    drop(app.apply_workspace_model_update(ModelUpdate::Read(later)));
    assert_eq!(sidebar_names(&app), ["gamma", "alpha", "beta"]);
    drop(app.apply_workspace_model_update(ModelUpdate::ProjectMoveAnswered { refused: false }));
    assert_eq!(sidebar_names(&app), ["beta", "gamma", "alpha"]);
}

#[test]
fn a_terminal_retirement_proof_requires_the_surface_in_the_committed_close() {
    use crate::model::CardKind;
    use crate::workspace_model::views::{CapturedTerminalSource, Change, Pane, Scope};

    let mut app = crate::app::tests::context_inspector_test_app(true);
    let registry = uuid::Uuid::new_v4();
    app.workspace_model.identity = registry;
    let card = app.durable.cards[0].id;
    let native = {
        let state = app.card_state_mut(card).unwrap();
        let CardKind::Terminal(terminal) = &mut state.kind else {
            panic!("terminal fixture");
        };
        terminal.continuity = TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("host"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
        };
        terminal.clone()
    };
    let before = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    let scope = Scope::Channel(ChannelId::new());
    let edit = |before: Pane, captured: bool| {
        let repository = PathBuf::from("/repo");
        let capture = captured.then(|| CapturedTerminalSource {
            registry,
            repository: repository.clone(),
            scope: scope.clone(),
            view_revision: 1,
            model_sequence: 1,
            before: Box::new(before.clone()),
        });
        ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry,
                repository,
                before,
                terminal: None,
                capture,
            },
        }
    };
    let close = |identity, closed| EdgeChanges {
        identity: Some(identity),
        views: Default::default(),
        effects: EditEffects {
            closed,
            ..Default::default()
        },
    };
    app.observe_terminal_retirement(2, &edit(before.clone(), true), &close(registry, vec![]));
    app.observe_terminal_retirement(
        2,
        &edit(before.clone(), false),
        &close(registry, vec![card]),
    );
    app.observe_terminal_retirement(
        2,
        &edit(before.clone(), true),
        &close(uuid::Uuid::new_v4(), vec![card]),
    );
    assert!(app.shared_views.terminal_retirements.is_empty());

    app.shared_views.view_sequences.insert(scope.clone(), 3);
    app.observe_terminal_retirement(2, &edit(before.clone(), true), &close(registry, vec![card]));
    assert!(app.shared_views.terminal_retirements.is_empty());

    app.observe_terminal_retirement(4, &edit(before.clone(), true), &close(registry, vec![card]));
    // A second delivery of the same close can follow an unrelated scoped
    // update. It cannot withdraw the witness from the first delivery.
    app.shared_views.view_sequences.insert(scope.clone(), 5);
    app.observe_terminal_retirement(4, &edit(before.clone(), true), &close(registry, vec![card]));
    let witness = &app.shared_views.terminal_retirements[&card];
    assert_eq!(witness.terminal, native.id);
    assert_eq!(witness.sequence, 4);

    // A later peer switches back to native chat before closing it. The old
    // local terminal remains displayed until projection reconciles that edge.
    let chat = crate::chat::Session {
        id: native.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: native.launch.clone(),
            session_id: Some("provider-thread".into()),
            draft_model: None,
        },
        proof: native.continuity.live_proof(),
        terminal: Some(Box::new(native)),
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    app.observe_terminal_retirement(
        6,
        &edit(
            Pane {
                kind: CardKind::Chat(chat),
                ..before
            },
            true,
        ),
        &close(registry, vec![card]),
    );
    assert!(app.shared_views.terminal_retirements.is_empty());
}

#[test]
fn a_terminal_retirement_witness_cannot_outlive_its_projected_close() {
    use crate::workspace_model::views::{Pane, Scope, View};

    for replacement_registry in [false, true] {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        let registry = uuid::Uuid::new_v4();
        app.workspace_model.identity = registry;
        let state = &app.durable.cards[0];
        let CardKind::Terminal(terminal) = &state.kind else {
            panic!("terminal fixture");
        };
        let pane = Pane::from_card(state, None).unwrap();
        app.shared_views.terminal_retirements.insert(
            pane.id,
            super::super::shared_views::TerminalRetirement {
                terminal: terminal.id,
                sequence: 4,
            },
        );
        let mut snapshot = WorkspaceModel {
            identity: registry,
            sequence: 5,
            ..Default::default()
        };

        if replacement_registry {
            snapshot.identity = uuid::Uuid::new_v4();
        } else {
            // A normal reconnect sees that the previously retired
            // alias is once again live in an authoritative view.
            let mut view = View::empty(Scope::Channel(ChannelId::new()));
            view.panes.push(pane);
            snapshot.views.push(view);
        }
        assert!(app.install_workspace_model_snapshot(snapshot));
        assert!(app.shared_views.terminal_retirements.is_empty());
    }
}

#[test]
fn source_bound_closes_settle_on_replacement_or_retry_exhaustion() {
    use crate::{
        model::{CardId, CardKind, LaunchRecipe},
        workspace_model::views::{Change, Pane, Scope, View},
    };
    for (pending, replaced, placement_only) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let scope = Scope::Channel(ChannelId::new());
        let operation = uuid::Uuid::new_v4();
        let before = Pane {
            id: CardId::new(),
            title: "Pane".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: pending,
            width_fraction: 0.5,
            scope: None,
            kind: if pending || placement_only {
                CardKind::Terminal(crate::app::fresh_terminal_session(
                    LaunchRecipe::shell("/repo".into()).unwrap(),
                ))
            } else {
                let (_, _, pane, _) = unloaded_chat_label_fixture();
                pane.kind
            },
        };
        let placement = placement_only.then(|| before.clone());
        let change = if placement_only {
            Change::Remove { id: before.id }
        } else {
            Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/repo".into(),
                before: before.clone(),
                terminal: None,
                capture: None,
            }
        };
        let mut replacement = before;
        if pending {
            replacement.pending_terminal_start = false;
        } else if replaced {
            let id = crate::model::TerminalId::new();
            match &mut replacement.kind {
                CardKind::Chat(session) => session.id = id,
                CardKind::Terminal(session) => session.id = id,
                _ => unreachable!(),
            }
        }
        let mut current = View::empty(scope.clone());
        current.revision = 2;
        current.panes.push(replacement);
        let edit = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: if placement_only { current.revision } else { 1 },
            operation,
            change: change.clone(),
        };
        let attempts = if placement_only {
            0
        } else if replaced {
            1
        } else {
            VIEW_CONFLICT_RETRIES + 1
        };
        let mut expected = edit.clone();
        let mut authoritative = current.clone();
        let (mut client, server) = publisher_connection(move |peer, proof| {
            if placement_only {
                // A cold registry conversion reused the original revision
                // for a different pane source. No write may go out.
                let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ReadWorkspaceView {
                        scope: authoritative.scope.clone(),
                    }
                );
                publisher_reply(
                    peer,
                    proof,
                    request.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceView {
                            view: Some(authoritative.clone()),
                            sequence: 2,
                        },
                    },
                );
            }
            for attempt in 0..attempts {
                let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ApplyWorkspaceEdit {
                        edit: expected.clone()
                    }
                );
                publisher_reply(
                    peer,
                    proof,
                    request.request_id,
                    ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::ViewConflict,
                        "Changed view",
                        true,
                    )),
                );
                let request: ClientEnvelope = read_frame(peer).unwrap().unwrap();
                assert_eq!(
                    request.request,
                    ClientRequest::ReadWorkspaceView {
                        scope: authoritative.scope.clone()
                    }
                );
                authoritative.revision = attempt + 2;
                publisher_reply(
                    peer,
                    proof,
                    request.request_id,
                    ServerMessage::Response {
                        response: ServerResponse::WorkspaceView {
                            view: Some(authoritative.clone()),
                            sequence: authoritative.revision,
                        },
                    },
                );
                let ModelEdit::ChangeView {
                    expected_revision, ..
                } = &mut expected
                else {
                    unreachable!()
                };
                *expected_revision = authoritative.revision;
            }
            assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
        });
        // The publisher reconnected before it received this queued Close.
        let mut mirror = Mirror::default();
        mirror.install_at(scope, Some(current.clone()), 2);
        let (updates, received) = async_channel::unbounded();
        let mut request = ModelRequest::from(edit);
        request.placement_close = placement.map(|pane| (uuid::Uuid::nil(), Box::new(pane)));
        send_with_mirror(&mut client, &request, &updates, &mut mirror).unwrap();
        drop(client);
        server.join().unwrap();
        if !placement_only {
            current.revision = attempts + 1;
        }
        assert!(matches!(
            received.try_recv().unwrap(),
            ModelUpdate::ScopeConflicted { operation: refused, change: actual, views, .. }
                if refused == operation && actual == change && views.views == [current]
        ));
    }
}

fn device_project_open(repository: &str) -> (ModelRequest, Arc<DeviceProjectPick>) {
    let pick = Arc::new(DeviceProjectPick::new(NO_REGISTRY, repository.into()));
    let request = ModelRequest {
        device_project_pick: Some(Arc::clone(&pick)),
        ..ModelEdit::OpenProject {
            repository: repository.into(),
            name: "Project".into(),
            kind: crate::model::ProjectKind::Folder,
        }
        .into()
    };
    (request, pick)
}

#[test]
fn cancel_hangs_up_on_a_device_project_open_the_registry_has_not_answered() {
    let (request, pick) = device_project_open("/srv/project");
    let (admitted, waiting) = std::sync::mpsc::channel();
    let (mut client, server) = publisher_connection(move |peer, _| {
        let open: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            open.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: ModelEdit::OpenProject { .. }
            }
        ));
        admitted.send(()).unwrap();
        // The daemon refuses an open whose requester has left before the
        // registry applies it; the window must leave rather than wait.
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    let (updates, received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    queued.send_blocking(request).unwrap();
    drop(queued);
    let mut pending = None;
    std::thread::scope(|scope| {
        let publisher =
            scope.spawn(|| publish_with_client(&updates, &requests, &mut pending, &mut client));
        waiting.recv().unwrap();
        pick.withdraw();
        // Ending at once, rather than failing, reconnects without a pause.
        assert_eq!(publisher.join().unwrap(), Ok(()));
    });
    server.join().unwrap();
    assert!(pending.is_none());
    assert!(
        received.try_recv().is_err(),
        "a withdrawn open has no answer to settle"
    );
}

#[test]
fn a_device_project_open_withdrawn_before_or_after_sending_leaves_the_connection_alone() {
    let (withdrawn, early) = device_project_open("/srv/withdrawn");
    let (answered, late) = device_project_open("/srv/answered");
    let next = ModelEdit::RetitleChannel {
        id: ChannelId::new(),
        title: "Manual name".into(),
    };
    let expected = next.clone();
    let (mut client, server) = publisher_connection(move |peer, proof| {
        let open: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert!(matches!(
            &open.request,
            ClientRequest::ApplyWorkspaceEdit {
                edit: ModelEdit::OpenProject { repository, .. }
            } if repository == std::path::Path::new("/srv/answered")
        ));
        let mut model = WorkspaceModel::default();
        model.projects.push(crate::workspace_model::ModelProject {
            repository: "/srv/answered".into(),
            name: "Project".into(),
            kind: crate::model::ProjectKind::Folder,
            ordinal: 0,
        });
        publisher_reply(
            peer,
            proof,
            open.request_id,
            ServerMessage::Response {
                response: receipt_response(model),
            },
        );
        let read: ClientEnvelope = read_frame(peer).unwrap().unwrap();
        assert_eq!(
            read.request,
            ClientRequest::ApplyWorkspaceEdit { edit: expected }
        );
        publisher_reply(
            peer,
            proof,
            read.request_id,
            ServerMessage::Response {
                response: receipt_response(WorkspaceModel::default()),
            },
        );
        assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
    });
    early.withdraw();
    let (updates, received) = async_channel::unbounded();
    let (queued, requests) = async_channel::unbounded();
    queued.send_blocking(withdrawn).unwrap();
    queued.send_blocking(answered).unwrap();
    // The window settles the answered pick before the next edit is sent.
    let settle = updates.clone();
    let mut pending = None;
    std::thread::scope(|scope| {
        let publisher =
            scope.spawn(|| publish_with_client(&settle, &requests, &mut pending, &mut client));
        loop {
            if let ModelUpdate::DeviceProjectPicked { pick, result, .. } =
                received.recv_blocking().unwrap()
            {
                assert!(Arc::ptr_eq(&pick, &late));
                assert_eq!(result, Ok(()));
                break;
            }
        }
        late.withdraw();
        queued.send_blocking(next.into()).unwrap();
        drop(queued);
        assert_eq!(
            publisher.join().unwrap(),
            Err("the window stopped publishing".into())
        );
    });
    drop(client);
    server.join().unwrap();
    assert!(pending.is_none());
}

#[test]
fn cancel_racing_the_answer_reports_the_connection_it_ended() {
    for cancel_first in [true, false] {
        let (_, pick) = device_project_open("/srv/raced");
        let (client, server) = publisher_connection(|peer, _| {
            assert!(read_frame::<ClientEnvelope>(peer).unwrap().is_none());
        });
        assert!(pick.sending_on(&client));
        // The answer is in; the publisher has not yet released the hangup.
        if cancel_first {
            pick.withdraw();
            pick.answered();
        } else {
            pick.answered();
            pick.withdraw();
        }
        assert_eq!(pick.hung_up(), cancel_first);
        assert!(pick.is_withdrawn());
        drop(client);
        server.join().unwrap();
    }
}

/// A window that asks for the channel of panes in none hears of the one the
/// daemon chose, after the model that holds it. A daemon that predates the
/// question answers at once, and the window makes the channel itself.
#[test]
fn asking_for_a_strips_channel_reports_the_one_the_daemon_chose() {
    use crate::terminal::ipc::named::{CheckoutChannel, CheckoutChannelReply};

    let request = ChannelId::new();
    let chosen = ChannelId::new();
    let model = WorkspaceModel {
        identity: uuid::Uuid::new_v4(),
        sequence: 3,
        ..WorkspaceModel::default()
    };
    let publication = ModelRequest {
        strip_channel: true,
        ..ModelEdit::CreateChannel {
            id: request,
            repository: "/repo/.git".into(),
            title: "feature".into(),
            title_source: crate::model::ChannelTitleSource::Manual,
            checkout: Some("/feature".into()),
        }
        .into()
    };

    let (mut client, server) = test_server::checkout_channel_publisher(
        CheckoutChannel {
            id: request,
            repository: "/repo/.git".into(),
            checkout: Some("/feature".into()),
            title: "feature".into(),
        },
        CheckoutChannelReply {
            channel: chosen,
            created: false,
        },
        model.clone(),
    );
    let (send_updates, updates) = async_channel::unbounded();
    send_with_mirror(
        &mut client,
        &publication,
        &send_updates,
        &mut Mirror::default(),
    )
    .unwrap();
    assert!(matches!(
        updates.try_recv().unwrap(),
        ModelUpdate::Read(read) if read == model
    ));
    assert!(matches!(
        updates.try_recv().unwrap(),
        ModelUpdate::StripChannelAnswered { request: asked, channel: Some(channel) }
            if asked == request && channel == chosen
    ));
    assert!(updates.try_recv().is_err());
    drop(client);
    server.join().unwrap();

    let (mut older, server) = test_server::publisher_connection(|_, _| {});
    send_with_mirror(
        &mut older,
        &publication,
        &send_updates,
        &mut Mirror::default(),
    )
    .unwrap();
    assert!(matches!(
        updates.try_recv().unwrap(),
        ModelUpdate::StripChannelAnswered { request: asked, channel: None } if asked == request
    ));
    assert!(updates.try_recv().is_err());
    drop(older);
    server.join().unwrap();
}
