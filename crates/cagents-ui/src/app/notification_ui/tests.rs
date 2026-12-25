mod authority;
mod control_connection;
mod unfinished;

use super::*;
use crate::agent::Provider;

#[test]
fn a_terminal_mid_close_refusing_presence_raises_no_notice() {
    use crate::control::ControlError;
    use crate::terminal_ipc::ProtocolErrorCode;
    let remote = |code, retryable| ControlError::Remote {
        code,
        message: "Terminal is completing retirement; retry when cleanup settles".into(),
        retryable,
    };
    assert_eq!(
        presence_refusal_notice(&remote(ProtocolErrorCode::TerminalUnavailable, true)),
        None
    );
    assert!(
        presence_refusal_notice(&remote(ProtocolErrorCode::TerminalUnavailable, false)).is_some()
    );
    assert!(presence_refusal_notice(&remote(ProtocolErrorCode::Internal, true)).is_some());
}

#[test]
fn notification_preview_projection_reuses_text_and_retires_acknowledged_context() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let session = TerminalId::new();
    let mut event = crate::notifications::Event::session(
        session,
        crate::agent::Provider::Codex,
        "/repo".into(),
        crate::notifications::Evidence {
            key: "response".into(),
            kind: crate::notifications::Kind::Succeeded,
        },
    );
    event.content = Some(crate::notifications::Content {
        conversation: "Example".into(),
        preview: "Ready to review.".into(),
        request: None,
    });
    let mut notice = crate::notifications::Notice {
        id: uuid::Uuid::new_v4(),
        event,
        delivered: true,
        acknowledged: false,
        window: None,
    };
    let snapshot = |notice| Snapshot {
        notices: vec![notice],
        diagnostic: None,
    };
    drop(app.update_notifications(Action::Snapshot(snapshot(notice.clone()))));
    let allocation = app.notification_ui.previews[&session].text.as_ptr();
    drop(app.update_notifications(Action::Snapshot(snapshot(notice.clone()))));
    assert_eq!(
        app.notification_ui.previews[&session].text.as_ptr(),
        allocation,
        "unchanged journal records must not reformat and reallocate every snapshot"
    );
    notice.acknowledged = true;
    drop(app.update_notifications(Action::Snapshot(snapshot(notice))));
    assert!(!app.notification_ui.previews.contains_key(&session));
}

#[test]
fn notification_channel_preview_moves_to_unread_card_before_broker_reply() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    app.settings.notifications.message_previews = true;
    let first = app.durable.cards[0].clone();
    let second = crate::app::tests::terminal_card_state();
    let sessions = [
        card_session(&first).unwrap(),
        card_session(&second).unwrap(),
    ];
    let project = ProjectId::new();
    let channel = ChannelId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Fixture".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(second.clone());
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: project,
        title: "Shared channel".into(),
        ordinal: 0,
        shared: false,
        cards: vec![first.id, second.id],
        focused: Some(first.id),
        checkout: None,
    });
    let notices = sessions
        .into_iter()
        .zip(["First unread result", "Second unread result"])
        .map(|(session, text)| {
            let mut event = crate::notifications::Event::session(
                session,
                Provider::Codex,
                "/repo".into(),
                crate::notifications::Evidence {
                    key: text.into(),
                    kind: crate::notifications::Kind::Succeeded,
                },
            );
            event.content = Some(crate::notifications::Content {
                conversation: "Fixture conversation".into(),
                preview: text.into(),
                request: None,
            });
            crate::notifications::Notice {
                id: uuid::Uuid::new_v4(),
                event,
                delivered: true,
                acknowledged: false,
                window: None,
            }
        })
        .collect::<Vec<_>>();
    let snapshot = Snapshot {
        notices,
        diagnostic: None,
    };
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    assert!(
        app.sidebar_model.projects[0].channels[0]
            .tooltip_for_test()
            .contains("First unread result")
    );
    drop(app.mark_cards_read(vec![first.id]));
    assert!(!app.sidebar_state.has_card_update(first.id));
    assert!(app.sidebar_state.has_card_update(second.id));
    assert!(!app.notification_ui.previews.contains_key(&sessions[0]));
    let row = &app.sidebar_model.projects[0].channels[0];
    assert!(row.tooltip_for_test().contains("Second unread result"));
    assert!(!row.tooltip_for_test().contains("First unread result"));
    // An older broker snapshot can arrive before the queued ACK commits.
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert!(!app.sidebar_state.has_card_update(first.id));
    assert!(app.sidebar_state.has_card_update(second.id));
    let row = &app.sidebar_model.projects[0].channels[0];
    assert!(row.tooltip_for_test().contains("Second unread result"));
    assert!(!row.tooltip_for_test().contains("First unread result"));
}

fn live_session(app: &mut Cagents) -> TerminalSession {
    let CardKind::Terminal(session) = &mut Arc::make_mut(&mut app.durable).cards[0].kind else {
        panic!("terminal fixture");
    };
    session.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("host"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    };
    session.clone()
}

#[test]
fn inbox_activation_ignores_prior_operations_and_changed_runtime_proofs() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let fresh = live_session(&mut app);
    let lineage = crate::agent_execution::Lineage(fresh.id);
    let old = uuid::Uuid::new_v4();
    let current = uuid::Uuid::new_v4();
    app.notification_ui.inbox_activation = Some((lineage, current));
    let cards = app.durable.cards.clone();
    let focus = app.workspace.focused();
    drop(app.update_notifications(Action::InboxResolved {
        lineage,
        operation: old,
        result: Ok(Box::new(fresh.clone())),
    }));
    assert_eq!(
        app.notification_ui.inbox_activation,
        Some((lineage, current))
    );
    let mut replaced = fresh;
    replaced.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("replacement"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("incarnation"),
    };
    drop(app.update_notifications(Action::InboxResolved {
        lineage,
        operation: current,
        result: Ok(Box::new(replaced)),
    }));
    assert!(app.notification_ui.inbox_activation.is_none());
    assert_eq!(app.durable.cards, cards);
    assert_eq!(app.workspace.focused(), focus);
    assert!(
        app.status
            .as_ref()
            .unwrap()
            .message
            .contains("Messages remain unread")
    );
}

#[test]
fn inbox_activation_keeps_saved_cards_and_message_acknowledgement_separate() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let fresh = live_session(&mut app);
    let lineage = crate::agent_execution::Lineage(fresh.id);
    let operation = uuid::Uuid::new_v4();
    app.notification_ui.inbox_activation = Some((lineage, operation));
    let cards = app.durable.cards.clone();
    drop(app.update_notifications(Action::InboxResolved {
        lineage,
        operation,
        result: Ok(Box::new(fresh.clone())),
    }));
    assert!(app.notification_ui.inbox_activation.is_none());
    assert_eq!(app.workspace.focused(), Some(cards[0].id));
    assert_eq!(app.durable.focused, Some(cards[0].id));
    // Every saved field and the live-session proof survive activation.
    assert_eq!(app.durable.cards, cards);
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty()
    );
    assert!(
        app.status
            .as_ref()
            .unwrap()
            .message
            .contains("cagents inbox")
    );
    // Duplicate completion cannot act again, and a later explicit
    // lifecycle activation cancels an in-flight inbox activation.
    drop(app.update_notifications(Action::InboxResolved {
        lineage,
        operation,
        result: Err(()),
    }));
    assert!(
        app.status
            .as_ref()
            .unwrap()
            .message
            .contains("cagents inbox")
    );
    app.notification_ui.inbox_activation = Some((lineage, uuid::Uuid::new_v4()));
    drop(app.update_notifications(Action::Activated(Target::Session(fresh.id))));
    assert!(app.notification_ui.inbox_activation.is_none());
    let mut changed_launch = fresh.clone();
    changed_launch.launch.working_directory = "/another".into();
    assert!(!same_live_terminal(&changed_launch, &fresh));
    changed_launch = fresh.clone();
    changed_launch.id = TerminalId::new();
    assert!(!same_live_terminal(&changed_launch, &fresh));
}

#[test]
fn every_test_notification_answer_is_reported_with_its_own_severity() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    for _ in 0..2 {
        let _ = app.update(Message::NotificationUi(Action::Tested(Ok(
            TestOutcome::Sent,
        ))));
    }
    // A repeat is still news: the entry moves up and counts it, rather
    // than the second press going unanswered.
    let latest = app.notices.recent().next().unwrap();
    assert_eq!(latest.notice.severity, NoticeSeverity::Success);
    assert_eq!(latest.repeats, 2);

    let _ = app.update(Message::NotificationUi(Action::Tested(Ok(
        TestOutcome::TimedOut,
    ))));
    assert_eq!(
        app.notices.recent().next().unwrap().notice.severity,
        NoticeSeverity::Error
    );
}

#[test]
fn a_test_notification_is_not_requested_again_while_one_is_pending() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.notification_ui.testing = true;
    let _ = app.update_notifications(Action::Test);
    assert!(app.notification_ui.testing);
    let reason = "the daemon closed the connection before responding";
    let _ = app.update_notifications(Action::Tested(Err(reason.into())));
    assert!(!app.notification_ui.testing);
    let notice = app.status.take().expect("Test notification answers");
    app.report_notice_under(
        notice,
        &crate::daemon_health::State::Unreachable {
            since: std::time::SystemTime::UNIX_EPOCH,
        },
    );
    assert!(
        app.notices
            .recent()
            .next()
            .unwrap()
            .notice
            .details
            .as_deref()
            .is_some_and(|details| details.contains(reason))
    );
}

#[test]
fn completed_run_activation_opens_history_without_mounting_a_provider() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let original = app
        .durable
        .cards
        .iter()
        .filter(|card| matches!(card.kind, CardKind::Chat(_) | CardKind::Terminal(_)))
        .count();
    let run = crate::model::RunId::new();
    // Restoring an automation card starts a list read before its cold
    // notification activation reaches the UI.
    drop(app.update_automation_ui(crate::automation_ui::Action::Refresh));
    drop(app.update_notifications(Action::Activated(Target::AgentRun(run))));
    assert!(
        app.durable
            .cards
            .iter()
            .any(|card| card.kind == CardKind::Automations && card.existence.is_open())
    );
    assert_eq!(
        app.durable
            .cards
            .iter()
            .filter(|card| matches!(card.kind, CardKind::Chat(_) | CardKind::Terminal(_)))
            .count(),
        original
    );
    assert!(matches!(
        app.card_state(app.workspace.focused().unwrap())
            .unwrap()
            .kind,
        CardKind::Automations
    ));
}
use crate::model::{ChannelId, ProjectChannel};

#[test]
fn review_notification_keeps_current_panes_and_acknowledges_only_that_review() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let focused = app.workspace.focused();
    let cards = app.durable.cards.clone();
    let request = crate::notifications::review::ReviewRequest {
        host: "github.com".into(),
        port: None,
        owner: "fixture".into(),
        repository: "repo".into(),
        number: 42,
        viewer: "viewer-node".into(),
        request: "request-node".into(),
    };
    let target = Target::PullRequest(request.clone());
    let event = crate::notifications::Event::review_requested(
        request,
        crate::notifications::Destination {
            application: Default::default(),
            window: instance::window_slot().into(),
        },
    );
    let clicked = uuid::Uuid::new_v4();
    let other = uuid::Uuid::new_v4();
    let mut unrelated = event.clone();
    if let Target::PullRequest(request) = &mut unrelated.target {
        request.number = 43;
        request.request = "other-request-node".into();
    }
    unrelated.evidence.key = "other-request-node".into();
    app.notification_ui.snapshot.notices = [(clicked, event), (other, unrelated)]
        .into_iter()
        .map(|(id, event)| crate::notifications::Notice {
            id,
            event,
            delivered: true,
            acknowledged: false,
            window: None,
        })
        .collect();

    drop(app.update_notifications(Action::Activated(target)));
    assert_eq!(app.workspace.focused(), focused);
    assert_eq!(app.durable.cards, cards);
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([clicked])
    );

    // Later review-monitor updates cannot reopen the clicked review.
    drop(app.update_review_requests(crate::app::review_request_ui::Action::Tick));
    assert_eq!(app.workspace.focused(), focused);
    assert_eq!(app.durable.cards, cards);
}

#[test]
fn background_window_keeps_attention_until_its_agent_is_focused() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let card = app.workspace.focused().unwrap();
    let session = card_session(&app.durable.cards[0]).unwrap();
    let id = uuid::Uuid::new_v4();
    let notice = crate::notifications::Notice {
        id,
        event: crate::notifications::Event {
            content: None,
            target: crate::notifications::Target::Session(session),
            source_session: Some(session),
            provider: Some(Provider::Claude),
            directory: Some("/tmp".into()),
            destination: None,
            evidence: crate::notifications::Evidence {
                key: "complete".into(),
                kind: crate::notifications::Kind::Succeeded,
            },
        },
        delivered: true,
        acknowledged: false,
        window: None,
    };
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![notice],
        diagnostic: None,
    })));
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty()
    );
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session)
    );
    assert!(
        !app.notification_ui.acknowledged_for_test(id),
        "return waits for qualified dwell"
    );
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: app.attention_focus_epoch,
    }));
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([id])
    );
}

/// A dwell ending on a pane with nothing unread, or a timer a later
/// focus superseded, changes nothing the projection reads; one that marks
/// an update read clears its sidebar attention.
#[test]
fn attention_dwell_projects_only_when_it_marks_something_read() {
    use super::super::terminal_output_tests::projections;
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = true;
    let card = app.workspace.focused().unwrap();
    assert!(app.pane_is_active(card));
    drop(app.sync_visible_attention());
    let epoch = app.attention_focus_epoch;
    assert!(app.visible_dwell_reads_nothing());
    let projected = projections();
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: epoch.wrapping_sub(1),
    }));
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert_eq!(projections(), projected, "nothing was unread");

    app.sidebar_state.observe_card_update(card);
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(!app.sidebar_state.has_card_update(card));
    assert_eq!(projections(), projected + 1, "the update was read");
}

#[test]
fn attention_same_card_conversation_replacement_owns_a_new_visibility_dwell() {
    for previous_dwell_completed in [false, true] {
        for sync_before_old_timer in [false, true] {
            let mut app = super::super::tests::context_inspector_test_app(false);
            drop(app.new_native_chat(Provider::Claude, Some("/tmp".into())));
            let card = app.workspace.focused().unwrap();
            let CardKind::Chat(previous) = &app.card_state(card).unwrap().kind else {
                panic!("the fixture opens a native chat draft");
            };
            let previous = previous.clone();
            let mut replacement = previous.clone();
            replacement.id = TerminalId::new();
            let mut snapshot = attention_snapshot(previous.id);
            let previous_notice = snapshot.notices[0].id;
            let replacement_snapshot = attention_snapshot(replacement.id);
            let replacement_notice = replacement_snapshot.notices[0].id;
            // The broker journal is global, including sessions this card
            // does not currently show. Each dwell must capture its owner.
            snapshot.notices.extend(replacement_snapshot.notices);
            drop(app.update_notifications(Action::Snapshot(snapshot)));
            app.core.set_main_window_id(Some(window::Id::RESERVED));
            app.refresh_ui.focused = true;
            drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
            let previous_epoch = app.attention_focus_epoch;
            assert_eq!(
                app.notification_ui.focused_session_for_test(),
                Some(previous.id)
            );
            assert!(!app.notification_ui.acknowledged_for_test(previous_notice));
            if previous_dwell_completed {
                drop(app.update(Message::AcknowledgeVisiblePane {
                    card,
                    epoch: previous_epoch,
                }));
                assert!(app.notification_ui.acknowledged_for_test(previous_notice));
            }

            // The same accepted producer is used when a first send gets a
            // fresh identity or a failed first send returns to its draft.
            app.replace_chat_conversation(card, replacement.clone());
            drop(app.open_chat(card, replacement.clone(), crate::chat::Intent::Start));
            assert_eq!(app.workspace.focused(), Some(card));
            if sync_before_old_timer {
                drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
            }
            drop(app.update(Message::AcknowledgeVisiblePane {
                card,
                epoch: previous_epoch,
            }));
            let replacement_epoch = app.attention_focus_epoch;
            assert_ne!(replacement_epoch, previous_epoch);
            assert_eq!(
                app.notification_ui.focused_session_for_test(),
                Some(replacement.id)
            );
            assert_eq!(
                app.notification_ui.acknowledged_for_test(previous_notice),
                previous_dwell_completed,
                "replacement cannot read its predecessor's journal notice"
            );
            assert!(
                !app.notification_ui
                    .acknowledged_for_test(replacement_notice),
                "neither a stale timer nor an already completed dwell transfers"
            );

            drop(app.update(Message::AcknowledgeVisiblePane {
                card,
                epoch: replacement_epoch,
            }));
            assert!(
                app.notification_ui
                    .acknowledged_for_test(replacement_notice)
            );
            assert_eq!(
                app.notification_ui.pending.lock().unwrap().acknowledged,
                if previous_dwell_completed {
                    BTreeSet::from([previous_notice, replacement_notice])
                } else {
                    BTreeSet::from([replacement_notice])
                },
                "the new dwell queues only notices actually owned by its session"
            );
        }
    }
}

#[test]
fn attention_terminal_relaunch_does_not_read_its_predecessors_captured_notice() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let previous = card_session(app.card_state(card).unwrap()).unwrap();
    let snapshot = attention_snapshot(previous);
    let notice = snapshot.notices[0].id;
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let previous_epoch = app.attention_focus_epoch;

    // Drop the launch task: exercise the real accepted relaunch and its
    // update tail without starting a terminal or contacting the daemon.
    drop(app.update(Message::RetryCard(card)));
    let CardKind::Terminal(replacement) = &app.card_state(card).unwrap().kind else {
        panic!("relaunch keeps the terminal card");
    };
    assert_ne!(replacement.id, previous);
    assert_eq!(replacement.predecessor, Some(previous));
    assert_eq!(app.workspace.focused(), Some(card));
    let replacement_epoch = app.attention_focus_epoch;
    assert_ne!(replacement_epoch, previous_epoch);
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: previous_epoch,
    }));
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: replacement_epoch,
    }));
    assert!(!app.notification_ui.acknowledged_for_test(notice));
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty()
    );
}

#[test]
fn attention_same_conversation_descriptor_enrichment_preserves_its_pending_dwell() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    drop(app.new_native_chat(Provider::Claude, Some("/tmp".into())));
    let card = app.workspace.focused().unwrap();
    let CardKind::Chat(session) = &app.card_state(card).unwrap().kind else {
        panic!("the fixture opens a native chat draft");
    };
    let mut enriched = session.clone();
    let snapshot = attention_snapshot(session.id);
    let notice = snapshot.notices[0].id;
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let epoch = app.attention_focus_epoch;

    enriched.launch.session_id = Some("provider-enriched-thread".into());
    app.commit_chat_session(card, enriched);
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    assert_eq!(app.attention_focus_epoch, epoch);
    assert!(!app.notification_ui.acknowledged_for_test(notice));
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([notice])
    );
}

/// A chat left in front here, while its person works from another computer,
/// must not read the notice that computer is about to show.
#[test]
fn a_window_nobody_uses_leaves_a_fresh_notice_unread() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.settings.notifications.while_focused = false;
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let session = card_session(&app.durable.cards[0]).unwrap();
    let snapshot = attention_snapshot(session);
    let id = snapshot.notices[0].id;
    drop(app.update_notifications(Action::Attended(Some(Side::Away))));
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert!(!app.notification_ui.acknowledged_for_test(id));
    // Nor does the time it has been in front, as after its chat reconnects.
    app.notification_ui.visible_pane = None;
    drop(app.sync_visible_attention());
    let (card, epoch) = (app.durable.cards[0].id, app.attention_focus_epoch);
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(!app.notification_ui.acknowledged_for_test(id));

    // Losing touch with that computer brings nobody back, and typing does.
    drop(app.update_notifications(Action::Attended(None)));
    drop(app.sync_visible_attention());
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(!app.notification_ui.acknowledged_for_test(id));
    drop(app.update_notifications(Action::Used));
    assert!(app.notification_ui.pending.lock().unwrap().used.is_some());
    assert!(!app.left_in_front());
    drop(app.sync_visible_attention());
    let epoch = app.attention_focus_epoch;
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(app.notification_ui.acknowledged_for_test(id));
}

/// So does returning to the window.
#[test]
fn a_window_someone_returns_to_reads_its_notice() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.settings.notifications.while_focused = false;
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let card = app.durable.cards[0].id;
    let snapshot = attention_snapshot(card_session(&app.durable.cards[0]).unwrap());
    let id = snapshot.notices[0].id;
    drop(app.update_notifications(Action::Attended(Some(Side::Away))));
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert!(!app.notification_ui.acknowledged_for_test(id));

    app.refresh_ui.focused = false;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let epoch = app.attention_focus_epoch;
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(app.notification_ui.acknowledged_for_test(id));
}

#[test]
fn opted_in_focused_alert_survives_snapshot_and_is_read_on_return() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    app.settings.notifications.while_focused = true;
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    let session = card_session(&app.durable.cards[0]).unwrap();
    let id = uuid::Uuid::new_v4();
    let snapshot = Snapshot {
        notices: vec![crate::notifications::Notice {
            id,
            event: crate::notifications::Event {
                content: None,
                target: crate::notifications::Target::Session(session),
                source_session: Some(session),
                provider: Some(Provider::Claude),
                directory: Some("/tmp".into()),
                destination: None,
                evidence: crate::notifications::Evidence {
                    key: "focused-completion".into(),
                    kind: crate::notifications::Kind::Succeeded,
                },
            },
            delivered: true,
            acknowledged: false,
            window: None,
        }],
        diagnostic: None,
    };
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty(),
        "notification snapshots must not withdraw an explicitly requested focused alert"
    );

    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        false,
    ))));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    assert!(
        !app.notification_ui.acknowledged_for_test(id),
        "return waits for qualified dwell"
    );
    let card = app.workspace.focused().unwrap();
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: app.attention_focus_epoch,
    }));
    assert_eq!(
        app.notification_ui.pending.lock().unwrap().acknowledged,
        BTreeSet::from([id])
    );
}

#[test]
fn attention_modal_visibility_updates_presence_and_invalidates_parent_dwell_without_card_changes() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = true;
    let card = app.workspace.focused().unwrap();
    let session = card_session(app.card_state(card).unwrap()).unwrap();
    drop(app.sync_visible_attention());
    app.sync_notification_presence();
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session)
    );
    let stale_epoch = app.attention_focus_epoch;
    let unchanged = Arc::as_ptr(&app.durable);
    app.settings_ui.reset_confirm = true;
    drop(app.sync_visible_attention());
    app.sync_notification_presence();
    assert_eq!(Arc::as_ptr(&app.durable), unchanged);
    assert_eq!(app.notification_ui.focused_session_for_test(), None);
    let id = uuid::Uuid::new_v4();
    drop(
        app.update(Message::NotificationUi(Action::Snapshot(Snapshot {
            notices: vec![crate::notifications::Notice {
                id,
                event: crate::notifications::Event {
                    content: None,
                    target: Target::Session(session),
                    source_session: Some(session),
                    provider: Some(Provider::Claude),
                    directory: Some("/tmp".into()),
                    destination: None,
                    evidence: crate::notifications::Evidence {
                        key: "parent-waiting-behind-modal".into(),
                        kind: crate::notifications::Kind::Waiting,
                    },
                },
                delivered: true,
                acknowledged: false,
                window: None,
            }],
            diagnostic: None,
        }))),
    );
    assert!(app.sidebar_state.has_card_update(card));
    assert!(!app.notification_ui.acknowledged_for_test(id));
    app.settings_ui.reset_confirm = false;
    drop(app.sync_visible_attention());
    app.sync_notification_presence();
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session)
    );
    let current_epoch = app.attention_focus_epoch;
    assert!(!app.notification_ui.acknowledged_for_test(id));
    assert_eq!(app.durable.focused, app.workspace.focused());
    let resize = app.workspace.resize_viewport(1200.0);
    drop(app.apply_viewport(resize, true, DurableChange::None));
    assert!(
        app.sidebar_state.has_card_update(card),
        "an unrelated viewport update cannot bypass visible dwell"
    );
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: stale_epoch,
    }));
    assert!(app.sidebar_state.has_card_update(card));
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: current_epoch,
    }));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(app.notification_ui.acknowledged_for_test(id));
}

#[test]
fn attention_background_journal_waits_for_current_visible_dwell() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let session = card_session(&app.durable.cards[0]).unwrap();
    let id = uuid::Uuid::new_v4();
    let notice = crate::notifications::Notice {
        id,
        event: crate::notifications::Event {
            content: None,
            target: crate::notifications::Target::Session(session),
            source_session: Some(session),
            provider: Some(Provider::Claude),
            directory: Some("/tmp".into()),
            destination: None,
            evidence: crate::notifications::Evidence {
                key: "complete".into(),
                kind: crate::notifications::Kind::Succeeded,
            },
        },
        delivered: true,
        acknowledged: false,
        window: None,
    };
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![notice],
        diagnostic: None,
    })));
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty()
    );
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let card = app.workspace.focused().unwrap();
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    let stale_epoch = app.attention_focus_epoch;
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session)
    );
    assert!(!app.notification_ui.acknowledged_for_test(id));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        false,
    ))));
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: stale_epoch,
    }));
    assert!(
        !app.notification_ui.acknowledged_for_test(id),
        "returning then leaving before dwell cannot read an unseen journal entry"
    );
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    let epoch = app.attention_focus_epoch;
    assert_ne!(epoch, stale_epoch);
    assert!(!app.notification_ui.acknowledged_for_test(id));
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(app.notification_ui.acknowledged_for_test(id));
    assert!(!app.sidebar_state.has_card_update(card));
}

#[test]
fn attention_opted_in_fresh_alert_survives_an_older_visibility_dwell() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let card = app.workspace.focused().unwrap();
    app.settings.notifications.while_focused = true;
    app.refresh_ui.focused = true;
    app.sync_notification_presence();
    let session = card_session(&app.durable.cards[0]).unwrap();
    let id = uuid::Uuid::new_v4();
    let snapshot = Snapshot {
        notices: vec![crate::notifications::Notice {
            id,
            event: crate::notifications::Event {
                content: None,
                target: crate::notifications::Target::Session(session),
                source_session: Some(session),
                provider: Some(Provider::Claude),
                directory: Some("/tmp".into()),
                destination: None,
                evidence: crate::notifications::Evidence {
                    key: "focused-completion".into(),
                    kind: crate::notifications::Kind::Succeeded,
                },
            },
            delivered: true,
            acknowledged: false,
            window: None,
        }],
        diagnostic: None,
    };
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    assert!(
        app.notification_ui
            .pending
            .lock()
            .unwrap()
            .acknowledged
            .is_empty(),
        "notification snapshots must not withdraw an explicitly requested focused alert"
    );

    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        false,
    ))));
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Focused(
        window::Id::RESERVED,
        true,
    ))));
    let epoch = app.attention_focus_epoch;
    assert!(!app.notification_ui.acknowledged_for_test(id));
    let newer = uuid::Uuid::new_v4();
    let mut next = snapshot.clone();
    let mut notice = next.notices[0].clone();
    notice.id = newer;
    notice.event.evidence.key = "newer-focused-completion".into();
    next.notices.push(notice);
    drop(app.update(Message::NotificationUi(Action::Snapshot(next))));
    assert!(!app.notification_ui.acknowledged_for_test(newer));
    drop(app.update(Message::AcknowledgeVisiblePane { card, epoch }));
    assert!(app.notification_ui.acknowledged_for_test(id));
    assert!(
        !app.notification_ui.acknowledged_for_test(newer),
        "an older dwell cannot withdraw a newer opted-in alert"
    );
    drop(app.mark_cards_read(vec![card]));
    assert!(
        app.notification_ui.acknowledged_for_test(newer),
        "explicit Mark Read retains its declared current scope"
    );
}

#[tokio::test]
async fn attention_committed_window_close_stops_claiming_viewed_content_during_exit_reap() {
    use crate::app::tests::window_close::{attach_writer, close_save_reply};

    let directory = tempfile::tempdir().unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(true);
    attach_writer(&mut app, directory.path());
    let session = live_session(&mut app);
    let card = app.workspace.focused().unwrap();
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.refresh_ui.focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session.id)
    );
    let close = app.update(Message::WindowCloseRequested(window));
    assert!(app.window_exit.exit.is_none());
    let receipt = close_save_reply(close).await;
    assert!(matches!(
        &receipt,
        Message::WindowCloseSaved { result: Ok(()), .. }
    ));
    // Deliver the real save receipt and hold the reap task it returns.
    drop(app.update(receipt));
    assert!(app.window_exit.exit.is_some());
    assert!(app.core.main_window_id().is_none());
    assert!(
        app.refresh_ui.focused,
        "the stale native focus bit is the regression control"
    );
    assert_eq!(app.notification_ui.focused_session_for_test(), None);
    let id = uuid::Uuid::new_v4();
    drop(
        app.update(Message::NotificationUi(Action::Snapshot(Snapshot {
            notices: vec![crate::notifications::Notice {
                id,
                event: crate::notifications::Event {
                    content: None,
                    target: Target::Session(session.id),
                    source_session: Some(session.id),
                    provider: Some(Provider::Claude),
                    directory: Some("/tmp".into()),
                    destination: None,
                    evidence: crate::notifications::Evidence {
                        key: "waiting-during-exit-reap".into(),
                        kind: crate::notifications::Kind::Waiting,
                    },
                },
                delivered: true,
                acknowledged: false,
                window: None,
            }],
            diagnostic: None,
        }))),
    );
    assert_eq!(app.notification_ui.focused_session_for_test(), None);
    assert!(!app.notification_ui.acknowledged_for_test(id));
    assert!(app.sidebar_state.has_card_update(card));
}

#[tokio::test]
async fn window_close_receipt_rechecks_background_edits_and_withdraws_attention() {
    use crate::app::tests::{
        context_inspector_test_app, insert_dirty_repository, terminal_card_state,
        window_close::{attach_writer, close_save_reply},
    };

    let directory = tempfile::tempdir().unwrap();
    let mut app = context_inspector_test_app(true);
    attach_writer(&mut app, directory.path());
    let session = live_session(&mut app);
    let focused = app.workspace.focused().unwrap();
    let background = terminal_card_state();
    let editor = background.id;
    std::sync::Arc::make_mut(&mut app.durable)
        .cards
        .push(background);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    assert_eq!(app.workspace.focused(), Some(focused));
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.refresh_ui.focused = true;

    let receipt = close_save_reply(app.update(Message::WindowCloseRequested(window))).await;
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(session.id)
    );
    insert_dirty_repository(&mut app, editor);
    drop(app.update(receipt));

    assert!(app.window_exit.exit.is_none());
    assert_eq!(app.core.main_window_id(), Some(window));
    assert_eq!(
        app.dialogs.dirty_repository_close.as_ref().unwrap().intent,
        crate::app::DirtyCloseIntent::Application(window)
    );
    assert_eq!(app.notification_ui.focused_session_for_test(), None);
}

#[test]
fn attention_early_window_close_modal_and_escape_fence_presence_and_old_dwell() {
    use cosmic::iced::futures::StreamExt;
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let terminal = live_session(&mut app);
    let card = app.workspace.focused().unwrap();
    let window = window::Id::unique();
    app.core.set_main_window_id(Some(window));
    app.refresh_ui.focused = true;
    app.settings.notifications.while_focused = true;
    drop(app.update(Message::RefreshUi(refresh_ui::Action::Tick)));
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(terminal.id)
    );
    let original_epoch = app.attention_focus_epoch;
    // This is a real close blocker retained outside the parent surface.
    app.automation_ui.update(crate::automation_ui::Action::New);
    app.automation_ui
        .update(crate::automation_ui::Action::Field(
            crate::automation_ui::Field::Name,
            "Keep this unsaved draft".into(),
        ));
    drop(app.update(Message::WindowCloseRequested(window)));
    assert_eq!(app.dialogs.transient_work_close, Some(window));
    assert!(app.modal_is_open());
    assert_eq!(app.notification_ui.focused_session_for_test(), None);
    assert_ne!(app.attention_focus_epoch, original_epoch);
    let id = uuid::Uuid::new_v4();
    drop(
        app.update(Message::NotificationUi(Action::Snapshot(Snapshot {
            notices: vec![crate::notifications::Notice {
                id,
                event: crate::notifications::Event {
                    content: None,
                    target: Target::Session(terminal.id),
                    source_session: Some(terminal.id),
                    provider: Some(Provider::Claude),
                    directory: Some("/tmp".into()),
                    destination: None,
                    evidence: crate::notifications::Evidence {
                        key: "waiting-behind-actual-close-dialog".into(),
                        kind: crate::notifications::Kind::Waiting,
                    },
                },
                delivered: true,
                acknowledged: false,
                window: None,
            }],
            diagnostic: None,
        }))),
    );
    assert!(app.sidebar_state.has_card_update(card));
    assert!(!app.notification_ui.acknowledged_for_test(id));
    let escape = app.update(Message::KeyEvent {
        event: keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        },
        captured: false,
    });
    // Drive only the actual Escape dismissal message. A newly scheduled
    // dwell remains a separate fenced message, not blanket task draining.
    if app.dialogs.transient_work_close.is_some() {
        let cancellations = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let Some(mut stream) = cosmic::iced::runtime::task::into_stream(escape) else {
                    return 0;
                };
                let mut cancellations = 0;
                while let Some(action) = stream.next().await {
                    if matches!(
                        action,
                        iced::runtime::Action::Output(cosmic::Action::App(
                            Message::CancelTransientWorkClose
                        ))
                    ) {
                        cancellations += 1;
                    }
                }
                cancellations
            });
        assert_eq!(
            cancellations, 1,
            "Escape must route the original close cancellation"
        );
        drop(app.update(Message::CancelTransientWorkClose));
    } else {
        drop(escape);
    }
    assert!(app.dialogs.transient_work_close.is_none());
    assert!(app.automation_ui.draft_dirty());
    assert_eq!(
        app.notification_ui.focused_session_for_test(),
        Some(terminal.id)
    );
    let current_epoch = app.attention_focus_epoch;
    assert_ne!(current_epoch, original_epoch);
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: original_epoch,
    }));
    assert!(app.sidebar_state.has_card_update(card));
    assert!(!app.notification_ui.acknowledged_for_test(id));
    drop(app.update(Message::AcknowledgeVisiblePane {
        card,
        epoch: current_epoch,
    }));
    assert!(!app.sidebar_state.has_card_update(card));
    assert!(app.notification_ui.acknowledged_for_test(id));
}

fn scheduled_attention_fixture() -> (Cagents, crate::agent_execution::Agent) {
    use crate::agent_execution::{Agent, Origin, Placement, Spec, Surface, Target as AgentTarget};
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    let repository = PathBuf::from("/tmp");
    let channel = ChannelId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Scheduled".into(),
        repository.clone(),
        Vec::new(),
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            id: channel,
            project_id: project,
            title: "Scheduled".into(),
            title_source: Default::default(),
            ordinal: 0,
            shared: true,
            cards: vec![],
            focused: None,
            checkout: None,
        });
    let CardKind::Terminal(mut console) = super::super::tests::terminal_card_state().kind else {
        unreachable!()
    };
    console.launch.working_directory = repository.clone();
    console.continuity = TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("scheduled-host"),
        boot_id: crate::model::BootId::new("scheduled-boot"),
        host_incarnation: crate::model::HostIncarnation::new("scheduled-incarnation"),
    };
    let placement = Placement::Channel(channel);
    let agent = Agent {
        id: crate::model::AgentId::new(),
        name: None,
        origin: Origin::Automation {
            id: uuid::Uuid::new_v4(),
        },
        spec: Spec {
            provider: crate::agent::Provider::Claude,
            account: None,
            target: AgentTarget {
                repository: repository.clone(),
                directory: repository.clone(),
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
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model.sequence = 1;
    app.workspace_model
        .channels
        .push(crate::workspace_model::ModelChannel {
            id: channel,
            repository,
            title: "Scheduled".into(),
            title_source: Default::default(),
            ordinal: 0,
            checkout: None,
            internal: false,
            agent_title: None,
        });
    app.chrome_ui
        .agent_labels
        .insert(agent.id, "Scheduled agent · Review".into());
    (app, agent)
}

#[test]
fn scheduled_activation_retries_when_only_unloaded_label_metadata_arrives() {
    let (mut app, agent) = scheduled_attention_fixture();
    let session = activation_session(&agent).unwrap().id();
    let card = CardId::from_uuid(agent.id.as_uuid());
    app.chrome_ui.agent_labels.clear();
    app.workspace_model.agents.push(agent.clone());
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.notification_ui.session_activation, Some(session));
    assert!(app.card_state(card).is_none());
    let sequence = app.workspace_model.sequence;
    drop(app.apply_workspace_model_update(
        crate::app::workspace_model_sync::ModelUpdate::AgentLabels(vec![(
            agent.id,
            "reviewer · Review the cards".into(),
        )]),
    ));
    assert!(app.card_state(card).is_none());
    app.complete_automation_pane_open_for_test(card);
    assert_eq!(
        app.workspace_model.sequence, sequence,
        "no unrelated model wake is needed"
    );
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(app.notification_ui.session_activation.is_none());
    assert_eq!(
        app.card_display_title(app.card_state(card).unwrap()),
        "reviewer · Review the cards"
    );
}

#[test]
fn attention_activation_adopts_only_the_exact_existing_scheduled_actor_after_watch_arrival() {
    let (mut app, agent) = scheduled_attention_fixture();
    let descriptor = activation_session(&agent).unwrap();
    let session = descriptor.id();
    let card = CardId::from_uuid(agent.id.as_uuid());
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.durable.cards.is_empty());
    let unchanged = Arc::as_ptr(&app.durable);
    app.workspace_model.agents.push(agent.clone());
    app.workspace_model.sequence += 1;
    assert_eq!(Arc::as_ptr(&app.durable), unchanged);
    drop(app.retry_notification_activation());
    assert_ne!(app.workspace.focused(), Some(card));
    assert!(app.card_state(card).is_none());
    app.complete_automation_pane_open_for_test(card);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.durable.active_channel, agent.channel());
    assert!(app.notification_ui.session_activation.is_none());
    let adopted = app.card_state(card).unwrap();
    assert!(
        matches!(&adopted.kind, CardKind::Terminal(actual) if crate::agent_execution::HostedSession::Terminal(actual.clone()).same_process(&descriptor))
    );
    assert!(matches!(app.cards.get(&card), Some(CardRuntime::Loading)));
    assert!(
        !app.chat_start_pending(card),
        "terminal activation cannot start a chat or replay a provider prompt"
    );
    let cards = app.durable.cards.len();
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.durable.cards.len(), cards);
}

#[test]
fn scheduled_attention_chat_activation_attaches_to_the_existing_native_proof_without_a_prompt() {
    let (mut app, mut agent) = scheduled_attention_fixture();
    let console = agent.console.take().unwrap();
    let session = crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        proof: console.continuity.live_proof(),
        terminal: None,
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: agent.spec.provider,
            session_id: None,
            recipe: console.launch,
            draft_model: None,
        },
    };
    agent.spec.surface = crate::agent_execution::Surface::Chat;
    agent.session = Some(crate::agent_execution::HostedSession::Chat(session.clone()));
    app.workspace_model.agents.push(agent.clone());
    drop(app.update_notifications(Action::Activated(Target::Session(session.id))));
    let card = CardId::from_uuid(agent.id.as_uuid());
    app.complete_automation_pane_open_for_test(card);
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(
        app.chat_start_pending(card),
        "existing native descriptor is attached, never synthesized"
    );
    assert!(
        matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(actual) if actual == &session)
    );
    assert_eq!(app.durable.cards.len(), 1);
}

#[test]
fn scheduled_attention_activation_uses_authenticated_current_placement_after_a_move() {
    let (mut app, mut agent) = scheduled_attention_fixture();
    let original = agent.spec.target.placement.clone();
    let destination = ChannelId::new();
    let mut local = app.durable.channels[0].clone();
    local.id = destination;
    local.title = "Moved destination".into();
    Arc::make_mut(&mut app.durable).channels.push(local);
    let mut shared = app.workspace_model.channels[0].clone();
    shared.id = destination;
    app.workspace_model.channels.push(shared);
    agent.placement = crate::agent_execution::Placement::Channel(destination);
    let session = activation_session(&agent).unwrap().id();
    app.workspace_model.agents.push(agent.clone());
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    app.complete_automation_pane_open_for_test(CardId::from_uuid(agent.id.as_uuid()));
    assert_eq!(
        agent.spec.target.placement, original,
        "accepted launch request remains immutable"
    );
    assert_eq!(app.durable.active_channel, Some(destination));
    assert_eq!(
        app.workspace.focused(),
        Some(CardId::from_uuid(agent.id.as_uuid()))
    );
    assert!(app.durable.channels[0].cards.is_empty());
}

#[test]
fn attention_activation_follows_saved_surface_and_legacy_display_without_rewriting_execution() {
    use crate::agent_execution::{HostedSession, Placement, Surface};
    use crate::workspace_model::views::{Pane, View};
    for (saved_chat, shared_uuid) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut app, mut agent) = scheduled_attention_fixture();
        let console = agent.console.clone().unwrap();
        let native = crate::chat::Session {
            native_continuity: Default::default(),
            id: if shared_uuid {
                console.id
            } else {
                TerminalId::new()
            },
            proof: console.continuity.live_proof(),
            terminal: None,
            owned_codex_listener: None,
            launch: crate::chat::Launch {
                provider: agent.spec.provider,
                session_id: None,
                recipe: console.launch.clone(),
                draft_model: None,
            },
        };
        agent.session = Some(HostedSession::Chat(native.clone()));
        agent.spec.surface = if saved_chat {
            Surface::Terminal
        } else {
            Surface::Chat
        };
        let original = agent.clone();
        app.project_ui
            .closed
            .insert(original.spec.target.repository.clone());
        let destination = ChannelId::new();
        let project = ProjectId::new();
        let repository = PathBuf::from("/legacy-display");
        app.sidebar_model.projects.push(SidebarProject::new(
            project,
            RepositoryId::new(),
            "Legacy display".into(),
            repository.clone(),
            vec![],
            vec![],
        ));
        let mut local = app.durable.channels[0].clone();
        local.id = destination;
        local.project_id = project;
        Arc::make_mut(&mut app.durable).channels.push(local);
        let mut shared = app.workspace_model.channels[0].clone();
        shared.id = destination;
        shared.repository = repository;
        app.workspace_model.channels.push(shared);
        let mut card = super::super::tests::terminal_card_state();
        card.id = CardId::from_uuid(agent.id.as_uuid());
        card.title = "Saved moved conversation".into();
        card.width_fraction = 0.65;
        card.kind = if saved_chat {
            CardKind::Chat(native.clone())
        } else {
            CardKind::Terminal(console.clone())
        };
        let pane = Pane::from_card(&card, Some(agent.spec.target.directory.clone())).unwrap();
        let mut source = View::empty(agent.channel().unwrap());
        source.retired.push(card.id);
        app.workspace_model.views = vec![
            source,
            View {
                scope: Placement::Channel(destination),
                revision: 2,
                panes: vec![pane.clone()],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            },
        ];
        app.workspace_model.agents.push(agent);
        let session = if saved_chat { console.id } else { native.id };
        drop(app.update_notifications(Action::Activated(Target::Session(session))));
        app.complete_automation_pane_open_for_test(card.id);
        assert_eq!(app.durable.active_channel, Some(destination));
        assert_eq!(app.workspace.focused(), Some(card.id));
        assert_eq!(app.card_state(card.id).unwrap().kind, card.kind);
        assert_eq!(app.card_state(card.id).unwrap().title, card.title);
        assert_eq!(app.card_state(card.id).unwrap().width_fraction, 0.65);
        assert!(app.durable.channels[0].cards.is_empty());
        let actual_session = if saved_chat { native.id } else { console.id };
        drop(app.update_notifications(Action::Activated(Target::Session(actual_session))));
        assert_eq!(app.workspace.focused(), Some(card.id));
        assert_eq!(
            app.durable.cards.len(),
            1,
            "counterpart and actual-surface clicks reuse one canonical pane"
        );
        assert_eq!(
            app.workspace_model.agents[0], original,
            "display-only activation preserves accepted cwd/spec/placement/provider/native actor"
        );
        app.project_ui
            .closed
            .remove(&original.spec.target.repository);
        drop(app.select_channel(original.channel().unwrap()));
        assert_ne!(app.workspace.focused(), Some(card.id));
        let focused = app.workspace.focused();
        let saved_cards = app.durable.cards.clone();
        let current = &mut app.workspace_model.agents[0];
        if saved_chat {
            let console = current.console.as_mut().unwrap();
            console.continuity = TerminalContinuity::RelaunchAvailable {
                recipe: console.launch.clone(),
                last_exit: None,
            };
        } else if let Some(HostedSession::Chat(native)) = &mut current.session {
            native.proof = None;
        }
        app.workspace_model.sequence += 1;
        drop(app.update_notifications(Action::Activated(Target::Session(session))));
        assert_eq!(
            app.workspace.focused(),
            focused,
            "the requested counterpart needs its own complete current proof even when the saved surface is proved, including shared UUIDs"
        );
        assert_eq!(app.durable.cards, saved_cards);
        app.workspace_model.agents[0] = original.clone();
        app.workspace_model.sequence += 1;
        app.workspace_model.views[1].panes[0].kind =
            super::super::tests::terminal_card_state().kind;
        drop(app.update_notifications(Action::Activated(Target::Session(session))));
        assert_eq!(
            app.workspace.focused(),
            focused,
            "replaced canonical ownership cannot reactivate a stale retained local pane"
        );
        assert_eq!(app.durable.cards, saved_cards);
        assert_eq!(app.workspace_model.agents[0], original);
    }
}

#[test]
fn attention_fresh_headless_pair_mounts_primary_once_without_replaying_provider() {
    use crate::agent_execution::HostedSession;
    let (mut app, mut agent) = scheduled_attention_fixture();
    let console = agent.console.clone().unwrap();
    let native = crate::chat::Session {
        native_continuity: Default::default(),
        id: console.id,
        proof: console.continuity.live_proof(),
        terminal: Some(Box::new(console.clone())),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: agent.spec.provider,
            session_id: None,
            recipe: console.launch.clone(),
            draft_model: None,
        },
    };
    agent.session = Some(HostedSession::Chat(native.clone()));
    let original = agent.clone();
    let id = CardId::from_uuid(agent.id.as_uuid());
    let initial_count = app.durable.cards.len();
    assert!(
        app.workspace_model
            .views
            .iter()
            .all(|view| view.panes.iter().all(|pane| pane.id != id))
    );
    app.workspace_model.agents.push(agent);
    drop(app.update_notifications(Action::Activated(Target::Session(console.id))));
    app.complete_automation_pane_open_for_test(id);
    assert_eq!(app.workspace.focused(), Some(id));
    assert_eq!(app.card_state(id).unwrap().kind, CardKind::Chat(native));
    assert_eq!(app.durable.cards.len(), initial_count + 1);
    assert_eq!(
        app.workspace_model.agents[0], original,
        "activation cannot rewrite or replay the actor"
    );
    drop(app.update_notifications(Action::Activated(Target::Session(console.id))));
    assert_eq!(app.workspace.focused(), Some(id));
    assert_eq!(
        app.durable.cards.len(),
        initial_count + 1,
        "repeated clicks reuse canonical membership"
    );
}

#[test]
fn attention_console_alias_defers_fresh_chat_until_exact_shared_reconciliation() {
    use crate::agent_execution::HostedSession;
    use crate::workspace_model::views::{Pane, View};
    let (mut app, mut agent) = scheduled_attention_fixture();
    let console = agent.console.clone().unwrap();
    let native = crate::chat::Session {
        native_continuity: Default::default(),
        id: console.id,
        proof: console.continuity.live_proof(),
        terminal: Some(Box::new(console.clone())),
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: agent.spec.provider,
            session_id: None,
            recipe: console.launch.clone(),
            draft_model: None,
        },
    };
    agent.session = Some(HostedSession::Chat(native));
    let canonical = CardId::from_uuid(agent.id.as_uuid());
    let alias = CardId::new();
    let original = agent.clone();
    app.workspace_model.agents.push(agent);
    app.workspace_model.views = vec![View {
        scope: original.placement.clone(),
        revision: 1,
        panes: vec![Pane {
            id: alias,
            title: "Existing console".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 1.0,
            scope: None,
            kind: CardKind::Terminal(console.clone()),
        }],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    }];
    drop(app.update_notifications(Action::Activated(Target::Session(console.id))));
    assert!(app.durable.cards.is_empty());
    assert_ne!(app.workspace.focused(), Some(canonical));
    assert_eq!(app.notification_ui.session_activation, Some(console.id));
    assert!(!app.chat_start_pending(canonical));
    assert_eq!(app.workspace_model.agents[0], original);

    // An actual shared alias migration publishes the canonical console.
    // Retry must attach that saved surface rather than create the primary.
    app.workspace_model.views[0].panes[0].id = canonical;
    app.workspace_model.views[0].retired.push(alias);
    app.workspace_model.views[0].revision += 1;
    app.workspace_model.sequence += 1;
    drop(app.retry_notification_activation());
    app.complete_automation_pane_open_for_test(canonical);
    assert_eq!(app.workspace.focused(), Some(canonical));
    assert_eq!(
        app.card_state(canonical).unwrap().kind,
        CardKind::Terminal(console.clone())
    );
    assert_eq!(app.durable.cards.len(), 1);
    assert!(!app.chat_start_pending(canonical));
    assert!(app.notification_ui.session_activation.is_none());
    assert_eq!(app.workspace_model.agents[0], original);
    drop(app.update_notifications(Action::Activated(Target::Session(console.id))));
    assert_eq!(app.durable.cards.len(), 1);
    assert_eq!(app.workspace.focused(), Some(canonical));
}

#[test]
fn attention_unmanaged_open_session_is_not_shadowed_by_its_retired_alias() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let session = card_session(app.card_state(card).unwrap()).unwrap();
    let mut alias = app.card_state(card).unwrap().clone();
    alias.id = CardId::new();
    alias.existence = super::super::project_ui::removed_existence("retired inventory alias");
    Arc::make_mut(&mut app.durable)
        .cards
        .insert(0, alias.clone());
    app.sidebar_state.observe_card_update(card);
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(
        !app.sidebar_state.has_card_update(card),
        "successful activation acknowledges the open exact session"
    );
    assert_eq!(app.card_state(alias.id).unwrap().existence, alias.existence);
    assert_eq!(app.durable.cards.len(), 2);
}

/// A finished run's pane names its reader once a restarted daemon opened it.
/// The daemon still knows the agent by the session that ran.
#[test]
fn a_finished_runs_notification_opens_the_session_its_agent_ran() {
    use crate::agent_execution::HostedSession;
    let (_, mut agent) = scheduled_attention_fixture();
    let mut ran = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: Provider::Claude,
            recipe: agent.console.as_ref().unwrap().launch.clone(),
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: agent.console.as_ref().unwrap().continuity.live_proof(),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: crate::chat::NativeContinuity::retained_actor_for(Provider::Claude),
    };
    agent.session = Some(HostedSession::Chat(ran.clone()));
    let original = ran.clone();
    let activation =
        |agent: &crate::agent_execution::Agent, shown: &crate::chat::Session| ManagedActivation {
            agent: agent.clone(),
            display: crate::workspace_model::views::ManagedDisplay {
                scope: agent.placement.clone(),
                pane: None,
            },
            session: HostedSession::Chat(shown.clone()),
        };
    ran.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    ran.proof.as_mut().unwrap().host_incarnation =
        crate::model::HostIncarnation::new("later-daemon");
    assert_eq!(
        activation(&agent, &ran).owner(),
        &HostedSession::Chat(original.clone())
    );
    // The daemon calls the agent of a run somebody opened theirs.
    agent.origin = crate::agent_execution::Origin::User;
    assert_eq!(
        activation(&agent, &ran).owner(),
        &HostedSession::Chat(original)
    );
    let mut other = ran;
    other.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    assert_eq!(
        activation(&agent, &other).owner(),
        &HostedSession::Chat(other)
    );
}

#[test]
fn pressing_the_alert_of_an_agent_without_a_pane_opens_and_shares_it() {
    use crate::workspace_model::views::{Change, View};

    let (mut app, mut agent) = scheduled_attention_fixture();
    agent.origin = crate::agent_execution::Origin::User;
    agent.name = Some("reviewer".into());
    let session = agent.console.as_ref().unwrap().id;
    let card = CardId::from_uuid(agent.id.as_uuid());
    let scope = agent.placement.clone();
    app.workspace_model.views = vec![View {
        revision: 1,
        ..View::empty(scope.clone())
    }];
    app.acknowledge_view_edit(scope.clone(), None);

    // The agent may reach this window after its alert.
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.notification_ui.session_activation, Some(session));

    // Without its label, nothing opens the pane unasked.
    app.chrome_ui.agent_labels.clear();
    app.workspace_model.agents.push(agent.clone());
    app.workspace_model.sequence += 1;
    assert!(app.adopt_execution_agent(&agent).is_none());
    assert!(app.card_state(card).is_none());

    drop(app.retry_notification_activation());
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.card_state(card).unwrap().title, "reviewer");
    assert_eq!(app.durable.cards.len(), 1);
    assert!(app.notification_ui.session_activation.is_none());
    assert!(
        app.shared_views
            .pending
            .iter()
            .any(|(_, owner, change)| owner == &scope
                && matches!(change, Change::Insert { pane, .. } if pane.id == card)),
        "other windows show the pane too"
    );
}

fn attention_snapshot(session: TerminalId) -> Snapshot {
    Snapshot {
        diagnostic: None,
        notices: vec![crate::notifications::Notice {
            id: uuid::Uuid::new_v4(),
            event: crate::notifications::Event::session(
                session,
                Provider::Claude,
                "/tmp".into(),
                crate::notifications::Evidence {
                    key: "canonical-unread".into(),
                    kind: crate::notifications::Kind::Waiting,
                },
            ),
            delivered: true,
            acknowledged: false,
            window: None,
        }],
    }
}

#[test]
fn notification_snapshot_rejects_invalid_managed_membership_without_alias_fallback() {
    for scenario in 0..4 {
        let (mut app, agent) = scheduled_attention_fixture();
        let session = activation_session(&agent).unwrap().id();
        let canonical = CardId::from_uuid(agent.id.as_uuid());
        app.workspace_model.agents.push(agent.clone());
        drop(app.adopt_execution_agent(&agent).unwrap());
        let mut alias = app.card_state(canonical).unwrap().clone();
        alias.id = CardId::new();
        let alias_id = alias.id;
        Arc::make_mut(&mut app.durable).cards.insert(0, alias);
        match scenario {
            0 => {
                let mut duplicate = agent.clone();
                duplicate.id = crate::model::AgentId::new();
                app.workspace_model.agents.push(duplicate);
            }
            1 => {
                let CardKind::Terminal(session) = &mut app.card_state_mut(canonical).unwrap().kind
                else {
                    unreachable!()
                };
                if let TerminalContinuity::Live {
                    host_incarnation, ..
                } = &mut session.continuity
                {
                    *host_incarnation = crate::model::HostIncarnation::new("replacement-host");
                }
            }
            2 => {
                app.card_state_mut(canonical).unwrap().existence =
                    super::super::project_ui::removed_existence("explicit canonical close");
            }
            3 => app.workspace_model.identity = crate::workspace_model::NO_REGISTRY,
            _ => unreachable!(),
        }
        let before = app.durable.clone();
        let model = app.workspace_model.clone();
        let focused = app.workspace.focused();
        let count = app.cards.len();
        drop(app.update_notifications(Action::Snapshot(attention_snapshot(session))));
        assert!(
            !app.sidebar_state.has_card_update(alias_id),
            "scenario{scenario}"
        );
        assert!(
            !app.sidebar_state.has_card_update(canonical),
            "scenario{scenario}"
        );
        assert!(
            Arc::ptr_eq(&before, &app.durable),
            "attribution cannot adopt or persist"
        );
        assert_eq!(app.workspace_model, model);
        assert_eq!(app.workspace.focused(), focused);
        assert_eq!(app.cards.len(), count);
        assert!(app.notification_ui.session_activation.is_none());
    }
}

#[test]
fn notification_snapshot_marks_unique_unmanaged_session_without_first_alias_routing() {
    for duplicate_open in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.refresh_ui.focused = false;
        let current = app.durable.cards[0].clone();
        let session = card_session(&current).unwrap();
        let mut alias = current.clone();
        alias.id = CardId::new();
        if !duplicate_open {
            alias.existence = super::super::project_ui::removed_existence("older closed alias");
        }
        let alias_id = alias.id;
        Arc::make_mut(&mut app.durable).cards.insert(0, alias);
        drop(app.update_notifications(Action::Snapshot(attention_snapshot(session))));
        assert_eq!(
            app.sidebar_state.has_card_update(current.id),
            !duplicate_open
        );
        assert!(!app.sidebar_state.has_card_update(alias_id));
    }
}

#[test]
fn attention_managed_activation_uses_canonical_identity_ahead_of_open_or_closed_aliases() {
    use crate::agent_execution::Origin;
    use crate::workspace_model::views::{Pane, View};
    for automation in [false, true] {
        for alias_open in [false, true] {
            let (mut app, mut agent) = scheduled_attention_fixture();
            if !automation {
                agent.origin = Origin::User;
            }
            let session = agent.console.as_ref().unwrap().id;
            let canonical = CardId::from_uuid(agent.id.as_uuid());
            app.workspace_model.agents.push(agent.clone());
            drop(app.adopt_execution_agent(&agent).unwrap());
            let card = app.card_state(canonical).unwrap().clone();
            app.workspace_model.views = vec![View {
                scope: agent.placement.clone(),
                revision: 1,
                panes: vec![
                    Pane::from_card(&card, Some(agent.spec.target.directory.clone())).unwrap(),
                ],
                retired: vec![],
                chat_pane_successions: Vec::new(),
            }];
            let mut alias = card.clone();
            alias.id = CardId::new();
            if !alias_open {
                alias.existence =
                    super::super::project_ui::removed_existence("retired inventory alias");
            }
            let alias_id = alias.id;
            let alias_existence = alias.existence.clone();
            let durable = Arc::make_mut(&mut app.durable);
            durable.cards.insert(0, alias);
            durable
                .chat_drafts
                .insert(alias_id, "Preserved alias draft".into());
            let other = ChannelId::new();
            let mut local = durable.channels[0].clone();
            local.id = other;
            local.cards.clear();
            local.focused = None;
            durable.channels.push(local);
            let mut shared = app.workspace_model.channels[0].clone();
            shared.id = other;
            app.workspace_model.channels.push(shared);
            drop(app.select_channel(other));
            assert_ne!(app.workspace.focused(), Some(canonical));
            if alias_open {
                // Drive the real alias blocker: both drafts must survive,
                // so shared reconciliation cannot establish uniqueness by
                // removing the earlier inventory alias.
                app.chat_ui = crate::app::chat_ui::State::with_drafts(HashMap::from([
                    (alias_id, "Preserved alias draft".into()),
                    (canonical, "Preserved canonical draft".into()),
                ]));
                app.acknowledge_view_edit(agent.placement.clone(), None);
                drop(app.reconcile_shared_views());
                assert!(app.shared_views.blocked.contains(&agent.placement));
                assert!(app.card_state(alias_id).unwrap().existence.is_open());
            }
            let snapshot = attention_snapshot(session);
            let notice = snapshot.notices[0].id;
            drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
            assert!(app.sidebar_state.has_card_update(canonical));
            assert!(!app.sidebar_state.has_card_update(alias_id));
            assert!(!app.notification_ui.acknowledged_for_test(notice));
            drop(app.update_notifications(Action::Activated(Target::Session(session))));
            app.complete_automation_pane_open_for_test(canonical);
            assert!(!app.sidebar_state.has_card_update(canonical));
            assert!(!app.sidebar_state.has_card_update(alias_id));
            assert!(app.notification_ui.acknowledged_for_test(notice));
            drop(app.update_notifications(Action::Snapshot(snapshot)));
            assert!(!app.sidebar_state.has_card_update(canonical));
            assert!(!app.sidebar_state.has_card_update(alias_id));
            assert_eq!(
                app.workspace.focused(),
                Some(canonical),
                "inventory alias order cannot determine managed activation identity"
            );
            assert_eq!(app.card_state(alias_id).unwrap().existence, alias_existence);
            // Only an open pane's draft is saved; a retired alias keeps
            // its card, and storage never held a draft for it.
            assert_eq!(
                app.durable.chat_drafts.get(&alias_id).map(String::as_str),
                alias_open.then_some("Preserved alias draft")
            );
            assert_eq!(app.durable.cards.len(), 2);
            assert_eq!(app.workspace_model.agents[0], agent);
            drop(app.select_channel(other));
            let focused = app.workspace.focused();
            Arc::make_mut(&mut app.durable)
                .cards
                .iter_mut()
                .find(|card| card.id == canonical)
                .unwrap()
                .existence =
                super::super::project_ui::removed_existence("explicit canonical close");
            // No view shows the agent any more, so nothing brings it back.
            app.workspace_model.views[0].panes.clear();
            let before = app.durable.cards.clone();
            drop(app.update_notifications(Action::Activated(Target::Session(session))));
            assert_eq!(app.workspace.focused(), focused);
            assert_eq!(
                app.durable.cards, before,
                "an open alias must not bypass explicit canonical closure"
            );
            assert!(app.notification_ui.session_activation.is_none());
        }
    }
}

#[test]
fn compact_attention_failed_news_is_distinct_from_working_and_unconfirmed_loss() {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    let card = app.durable.cards[0].id;
    let session = card_session(&app.durable.cards[0]).unwrap();
    let project = ProjectId::new();
    let channel = ChannelId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Attention".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "Agent".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    app.sidebar_state.set_card_activity(
        card,
        crate::agent::Activity::new(
            crate::agent::Provider::Codex,
            crate::agent::ActivityState::Working,
        ),
    );
    let notice = |kind, key: &str| crate::notifications::Notice {
        id: uuid::Uuid::new_v4(),
        acknowledged: false,
        delivered: true,
        window: None,
        event: crate::notifications::Event::session(
            session,
            crate::agent::Provider::Codex,
            "/repo".into(),
            crate::notifications::Evidence {
                key: key.into(),
                kind,
            },
        ),
    };
    let failed = notice(crate::notifications::Kind::Failed, "known-failed-turn");
    let loss = notice(crate::notifications::Kind::Interrupted, "observation-ended");
    let cancelled = notice(
        crate::notifications::Kind::Cancelled,
        "known-cancelled-turn",
    );
    drop(
        app.update(Message::NotificationUi(Action::Snapshot(Snapshot {
            notices: vec![failed.clone(), loss.clone(), cancelled.clone()],
            diagnostic: None,
        }))),
    );
    let summary = app.sidebar_state.project_attention(project);
    assert_eq!(
        summary.unread, 1,
        "three journal events still name one conversation"
    );
    assert_eq!(summary.failed, 0, "working again, it was tried again");
    assert_eq!(
        summary.working, 1,
        "historical failure does not stop live work"
    );
    assert_eq!(summary.state(), Some(sidebar::AttentionState::Working));
    assert_eq!(app.sidebar_model.projects[0].channels[0].attention, summary);
    let activity = |state| crate::agent::Activity::new(crate::agent::Provider::Codex, state);
    app.sidebar_state
        .set_card_activity(card, activity(crate::agent::ActivityState::Idle));
    app.refresh_sidebar_channels();
    let summary = app.sidebar_state.project_attention(project);
    assert_eq!((summary.failed, summary.unread), (1, 1));
    assert_eq!(summary.state(), Some(sidebar::AttentionState::Failed));
    let mut read_failed = failed;
    read_failed.acknowledged = true;
    drop(
        app.update(Message::NotificationUi(Action::Snapshot(Snapshot {
            notices: vec![read_failed, loss, cancelled],
            diagnostic: None,
        }))),
    );
    let summary = app.sidebar_state.project_attention(project);
    assert_eq!(
        summary.failed, 0,
        "an empty failed projection replaces the old one"
    );
    assert_eq!((summary.unconfirmed, summary.unread), (1, 1));
    app.sidebar_state
        .set_card_activity(card, activity(crate::agent::ActivityState::Working));
    app.refresh_sidebar_channels();
    let summary = app.sidebar_state.project_attention(project);
    assert_eq!((summary.unconfirmed, summary.unread), (0, 1));
    assert_eq!(summary.state(), Some(sidebar::AttentionState::Working));
    assert_eq!(
        app.sidebar_state.card_activity(card).unwrap().state,
        crate::agent::ActivityState::Working
    );
    drop(app.update(Message::Sidebar(SidebarAction::MarkChannelRead(channel))));
    assert_eq!(app.sidebar_state.project_attention(project).unread, 0);
    assert_eq!(app.sidebar_state.card_attention(card).failed, 0);
}

#[test]
fn compact_attention_empty_foreign_draft_alias_cannot_erase_canonical_failed_news() {
    use crate::workspace_model::views::{Pane, View};
    let (mut app, agent) = scheduled_attention_fixture();
    let session = agent.console.as_ref().unwrap().id;
    let canonical = CardId::from_uuid(agent.id.as_uuid());
    let channel = match &agent.placement {
        crate::agent_execution::Placement::Channel(channel) => *channel,
        _ => unreachable!(),
    };
    let project = app.durable.channels[0].project_id;
    app.workspace_model.agents.push(agent.clone());
    drop(app.adopt_execution_agent(&agent).unwrap());
    let card = app.card_state(canonical).unwrap().clone();
    app.workspace_model.views = vec![View {
        scope: agent.placement.clone(),
        revision: 1,
        panes: vec![Pane::from_card(&card, Some(agent.spec.target.directory.clone())).unwrap()],
        retired: vec![],
        chat_pane_successions: Vec::new(),
    }];
    let mut alias = card.clone();
    alias.id = CardId::new();
    let alias_id = alias.id;
    let foreign = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        foreign,
        RepositoryId::new(),
        "Legacy inventory".into(),
        "/foreign".into(),
        Vec::new(),
        Vec::new(),
    ));
    let mut foreign_channel = app.durable.channels[0].clone();
    foreign_channel.id = ChannelId::new();
    foreign_channel.project_id = foreign;
    foreign_channel.shared = false;
    foreign_channel.cards = vec![alias_id];
    foreign_channel.focused = None;
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.insert(0, alias);
    durable.channels.push(foreign_channel);
    app.chat_ui = chat_ui::State::with_drafts(HashMap::from([
        (alias_id, "Keep alias draft".into()),
        (canonical, "Keep canonical draft".into()),
    ]));
    app.acknowledge_view_edit(agent.placement.clone(), None);
    drop(app.reconcile_shared_views());
    assert!(app.shared_views.blocked.contains(&agent.placement));
    assert!(app.card_state(alias_id).unwrap().existence.is_open());
    assert_eq!(
        app.sidebar_state.card_attention(alias_id),
        sidebar::AttentionSummary::default()
    );
    app.refresh_ui.focused = false;
    let mut snapshot = attention_snapshot(session);
    snapshot.notices[0].event.evidence.kind = crate::notifications::Kind::Failed;
    let notice = snapshot.notices[0].id;
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    assert_eq!(app.sidebar_state.project_attention(project).unread, 1);
    assert_eq!(app.sidebar_state.project_attention(project).failed, 1);
    assert_eq!(
        app.sidebar_state.project_attention(foreign),
        sidebar::AttentionSummary::default()
    );
    assert!(!app.sidebar_state.has_card_update(alias_id));
    drop(app.update(Message::Sidebar(SidebarAction::MarkChannelRead(channel))));
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    assert_eq!(app.sidebar_state.project_attention(project).unread, 0);
    assert_eq!(app.sidebar_state.project_attention(project).failed, 0);
    assert!(app.notification_ui.acknowledged_for_test(notice));
    assert!(app.card_state(alias_id).unwrap().existence.is_open());
    let saved = app.persistent_workspace();
    let drafts = &saved.chat_drafts;
    assert_eq!(
        drafts.get(&alias_id).map(String::as_str),
        Some("Keep alias draft")
    );
    assert_eq!(
        drafts.get(&canonical).map(String::as_str),
        Some("Keep canonical draft")
    );
}

/// Unread news of a run that ended without an outcome asks the user to
/// look, without calling it a failure; a failure beside it says more,
/// and a stop says nothing beyond news.
#[test]
fn unread_unknown_outcomes_mark_a_card_without_reading_as_failures() {
    use crate::{notifications::Kind, sidebar::AttentionState};
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    let card = app.durable.cards[0].clone();
    let session = card_session(&card).unwrap();
    let mut snapshot = attention_snapshot(session);
    snapshot.notices[0].event.evidence.kind = Kind::Interrupted;
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    let attention = app.sidebar_state.card_attention(card.id);
    assert_eq!((attention.unconfirmed, attention.failed), (1, 0));
    assert_eq!(attention.state(), Some(AttentionState::Unconfirmed));

    let mut failed = snapshot.notices[0].clone();
    failed.id = uuid::Uuid::new_v4();
    failed.event.evidence.kind = Kind::Failed;
    snapshot.notices.push(failed);
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    let attention = app.sidebar_state.card_attention(card.id);
    assert_eq!((attention.unconfirmed, attention.failed), (0, 1));

    snapshot.notices.truncate(1);
    snapshot.notices[0].event.evidence.kind = Kind::Cancelled;
    drop(app.update_notifications(Action::Snapshot(snapshot)));
    let attention = app.sidebar_state.card_attention(card.id);
    assert_eq!(
        (attention.unread, attention.unconfirmed, attention.failed),
        (1, 0, 0)
    );
}

#[test]
fn model_only_attention_reprojection_clears_failed_news_without_an_unread_target() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.refresh_ui.focused = false;
    let card = app.durable.cards[0].clone();
    let session = card_session(&card).unwrap();
    let mut snapshot = attention_snapshot(session);
    snapshot.notices[0].event.evidence.kind = crate::notifications::Kind::Failed;
    drop(app.update_notifications(Action::Snapshot(snapshot.clone())));
    assert_eq!(app.sidebar_state.card_attention(card.id).failed, 1);

    // A new open alias makes an unmanaged session ambiguous. No second
    // journal Snapshot arrives, and attribution must not choose an alias.
    let mut alias = card.clone();
    alias.id = CardId::new();
    let alias_id = alias.id;
    Arc::make_mut(&mut app.durable).cards.push(alias);
    let updates = app.notification_attention_updates(&snapshot);
    assert!(updates.unread.is_empty());
    assert!(updates.concerns.is_empty());
    app.reproject_notification_unread();
    assert_eq!(app.sidebar_state.card_attention(card.id).failed, 0);
    assert_eq!(app.sidebar_state.card_attention(alias_id).failed, 0);
    assert_eq!(app.notification_ui.snapshot, snapshot);
    assert_eq!(
        app.durable.cards.len(),
        2,
        "projection neither adopts nor removes"
    );

    Arc::make_mut(&mut app.durable)
        .cards
        .retain(|known| known.id != alias_id);
    app.reproject_notification_unread();
    assert_eq!(app.sidebar_state.card_attention(card.id).failed, 1);
    assert_eq!(app.notification_ui.snapshot, snapshot);
}

#[test]
fn notification_snapshot_before_model_reprojects_canonical_unread_without_another_snapshot() {
    use super::super::workspace_model_sync::ModelUpdate;
    use crate::workspace_model::views::{Pane, View};
    for kind in [
        crate::notifications::Kind::Succeeded,
        crate::notifications::Kind::Failed,
    ] {
        for connected in [false, true] {
            for control in ["valid", "locally-acknowledged", "replaced-proof"] {
                let (mut app, agent) = scheduled_attention_fixture();
                let session = agent.console.as_ref().unwrap().id;
                let canonical = CardId::from_uuid(agent.id.as_uuid());
                app.workspace_model.agents.push(agent.clone());
                drop(app.adopt_execution_agent(&agent).unwrap());
                let card = app.card_state(canonical).unwrap().clone();
                app.workspace_model.views = vec![View {
                    scope: agent.placement.clone(),
                    revision: 1,
                    panes: vec![
                        Pane::from_card(&card, Some(agent.spec.target.directory.clone())).unwrap(),
                    ],
                    retired: vec![],
                    chat_pane_successions: Vec::new(),
                }];
                let mut alias = card.clone();
                alias.id = CardId::new();
                let alias_id = alias.id;
                Arc::make_mut(&mut app.durable).cards.insert(0, alias);
                app.chat_ui = crate::app::chat_ui::State::with_drafts(HashMap::from([
                    (alias_id, "Preserved alias draft".into()),
                    (canonical, "Preserved canonical draft".into()),
                ]));
                // Establish the actual initialized shared-view blocker. These
                // two live aliases cannot be made unique by discarding a draft.
                app.acknowledge_view_edit(agent.placement.clone(), None);
                drop(app.reconcile_shared_views());
                assert!(app.shared_views.blocked.contains(&agent.placement));
                app.refresh_ui.focused = false;
                let focus = app.workspace.focused();
                Arc::make_mut(&mut app.durable).workspace_model_identity =
                    Some(app.workspace_model.identity);
                let mut model = std::mem::take(&mut app.workspace_model).into_model();
                let mut snapshot = attention_snapshot(session);
                // A cold, already-completed source need not emit another runtime
                // activity transition or another identical broker snapshot.
                snapshot.notices[0].event.evidence.kind = kind;
                let notice = snapshot.notices[0].id;
                drop(app.update(Message::NotificationUi(Action::Snapshot(snapshot.clone()))));
                assert!(!app.sidebar_state.has_card_update(canonical));
                assert!(!app.sidebar_state.has_card_update(alias_id));
                if control == "locally-acknowledged" {
                    app.notification_ui.acknowledge(notice);
                }
                if control == "replaced-proof" {
                    let CardKind::Terminal(replaced) = &mut model.views[0].panes[0].kind else {
                        unreachable!()
                    };
                    replaced.continuity = TerminalContinuity::Live {
                        host_session_id: crate::model::HostSessionId::new("replacement-host"),
                        boot_id: crate::model::BootId::new("replacement-boot"),
                        host_incarnation: crate::model::HostIncarnation::new(
                            "replacement-incarnation",
                        ),
                    };
                }
                let update = if connected {
                    crate::app::workspace_model_sync::test_server::connected(model)
                } else {
                    // The refresh fills in rows of an already observed registry.
                    app.workspace_model.identity = model.identity;
                    ModelUpdate::Read(model)
                };
                drop(app.update(Message::WorkspaceModelObserved(Box::new(update))));
                assert_eq!(
                    app.sidebar_state.has_card_update(canonical),
                    control == "valid"
                );
                assert!(!app.sidebar_state.has_card_update(alias_id));
                assert_eq!(
                    app.sidebar_state.card_attention(canonical).failed,
                    usize::from(control == "valid" && kind == crate::notifications::Kind::Failed)
                );
                assert_eq!(
                    app.sidebar_state.card_attention(alias_id),
                    sidebar::AttentionSummary::default()
                );
                if control == "replaced-proof" {
                    // The replaced canonical pane is fenced with its alias,
                    // rather than the alias blocking the whole view.
                    assert!(app.shared_views.quarantined.contains(&canonical));
                    assert!(app.shared_views.quarantined.contains(&alias_id));
                } else {
                    assert!(app.shared_views.blocked.contains(&agent.placement));
                }
                assert!(app.card_state(alias_id).unwrap().existence.is_open());
                assert_eq!(app.card_state(canonical).unwrap().kind, card.kind);
                assert_eq!(
                    app.workspace.focused(),
                    focus,
                    "unread projection cannot focus or activate"
                );
                assert_eq!(
                    app.notification_ui.snapshot, snapshot,
                    "no second Snapshot was delivered"
                );
                assert_eq!(
                    app.notification_ui.acknowledged_for_test(notice),
                    control == "locally-acknowledged"
                );
                assert!(app.notification_ui.session_activation.is_none());
                assert!(!app.chat_start_pending(canonical));
                // The exact local ACK must also survive a later model replay.
                if control == "valid" {
                    drop(app.mark_cards_read(vec![canonical]));
                    let replay = app.workspace_model.clone();
                    drop(app.update(Message::WorkspaceModelObserved(Box::new(
                        ModelUpdate::Read(replay),
                    ))));
                    assert!(!app.sidebar_state.has_card_update(canonical));
                    assert!(!app.sidebar_state.has_card_update(alias_id));
                    assert!(app.notification_ui.acknowledged_for_test(notice));
                }
            }
        }
    }
}

#[test]
fn scheduled_attention_activation_waits_for_modal_and_preserves_local_close() {
    let (mut app, agent) = scheduled_attention_fixture();
    let session = activation_session(&agent).unwrap().id();
    app.workspace_model.agents.push(agent.clone());
    app.settings_ui.reset_confirm = true;
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    let generation = app.notification_ui.activation_generation;
    drop(app.update_notifications(Action::SessionActivationExpired {
        session,
        generation,
    }));
    assert_eq!(app.notification_ui.session_activation, Some(session));
    assert!(app.durable.cards.is_empty());
    app.settings_ui.reset_confirm = false;
    drop(app.retry_notification_activation());
    let card = CardId::from_uuid(agent.id.as_uuid());
    app.complete_automation_pane_open_for_test(card);
    assert_eq!(app.workspace.focused(), Some(card));
    let durable = Arc::make_mut(&mut app.durable);
    durable
        .cards
        .iter_mut()
        .find(|entry| entry.id == card)
        .unwrap()
        .existence = Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 1,
            reason: Some("closed locally".into()),
        },
    };
    app.status = None;
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert_eq!(app.durable.cards.len(), 1);
    assert!(app.notification_ui.session_activation.is_none());
    assert!(
        app.status.is_some(),
        "the person is told why nothing opened"
    );
}

/// A window that started again still has the pane saved as closed, though the
/// agent's next wait has listed it in its view since. The seed of that view
/// names the pane closed, so the alert waits for what the registry keeps.
#[test]
fn pressing_the_alert_opens_a_listed_agent_whose_pane_was_closed_here() {
    use crate::workspace_model::{
        ModelEdit,
        views::{Pane, View},
    };
    let closed_by_user = "closed by user";
    // What the window store saves for a pane it only left out.
    let omitted = "absent from a newer workspace snapshot";
    for (automation, reason, kept) in [
        (false, closed_by_user, false),
        (false, omitted, true),
        (true, closed_by_user, true),
    ] {
        let (mut app, mut agent) = scheduled_attention_fixture();
        if !automation {
            agent.origin = crate::agent_execution::Origin::User;
        }
        let scope = agent.placement.clone();
        let console = agent.console.clone().unwrap();
        let session = console.id;
        let card = CardId::from_uuid(agent.id.as_uuid());
        let mut saved = CardState {
            id: card,
            generation: 0,
            title: "Scheduled agent".into(),
            width_fraction: 0.5,
            existence: Existence::Open,
            kind: CardKind::Terminal(console),
        };
        let pane = Pane::from_card(&saved, Some(agent.spec.target.directory.clone())).unwrap();
        saved.existence = super::super::project_ui::removed_existence(reason);
        Arc::make_mut(&mut app.durable).cards.push(saved);

        // Pressed as the window starts, it waits for the shared views.
        let registry = std::mem::replace(
            &mut app.workspace_model.identity,
            crate::workspace_model::NO_REGISTRY,
        );
        drop(app.update_notifications(Action::Activated(Target::Session(session))));
        assert_eq!(app.notification_ui.session_activation, Some(session));

        app.workspace_model.identity = registry;
        app.workspace_model.views = vec![View {
            revision: 1,
            panes: vec![pane],
            ..View::empty(scope.clone())
        }];
        app.workspace_model.agents.push(agent);
        let (tx, rx) = crate::app::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = tx;
        app.publish_view_changes();
        let named = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|edit| match edit {
                ModelEdit::SeedView { closed, .. } => Some(closed),
                _ => None,
            })
            .expect("the window seeds its view");
        assert_eq!(named.contains(&card), reason == closed_by_user);
        drop(app.retry_notification_activation());
        app.complete_automation_pane_open_for_test(card);
        assert_eq!(app.notification_ui.session_activation, Some(session));
        assert!(!app.card_state(card).unwrap().existence.is_open());
        let attempts = app.notification_ui.activation_attempts;
        drop(app.retry_notification_activation());
        assert_eq!(
            app.notification_ui.activation_attempts, attempts,
            "nothing it waits for has changed"
        );

        if !kept {
            let view = &mut app.workspace_model.views[0];
            view.revision += 1;
            view.panes.clear();
            view.retired.push(card);
        }
        app.acknowledge_view_edit(scope, None);
        drop(app.retry_notification_activation());
        app.complete_automation_pane_open_for_test(card);
        assert_eq!(
            app.card_state(card).unwrap().existence.is_open(),
            kept,
            "automation {automation}, {reason}"
        );
        assert_eq!(app.workspace.focused() == Some(card), kept);
        assert_eq!(app.durable.cards.len(), 1);
        if kept {
            assert!(app.notification_ui.session_activation.is_none());
        }
    }
}

/// A seed the registry never answers doesn't hold the alert for good: it ends
/// as any other that can't open does, and a late answer opens nothing.
#[test]
fn an_alert_still_waiting_for_its_views_seed_expires() {
    use crate::workspace_model::views::{Pane, View};
    let (mut app, mut agent) = scheduled_attention_fixture();
    agent.origin = crate::agent_execution::Origin::User;
    let scope = agent.placement.clone();
    let console = agent.console.clone().unwrap();
    let session = console.id;
    let card = CardId::from_uuid(agent.id.as_uuid());
    let mut saved = CardState {
        id: card,
        generation: 0,
        title: "Scheduled agent".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Terminal(console),
    };
    let pane = Pane::from_card(&saved, Some(agent.spec.target.directory.clone())).unwrap();
    saved.existence = super::super::project_ui::removed_existence("closed by user");
    Arc::make_mut(&mut app.durable).cards.push(saved);
    app.workspace_model.views = vec![View {
        revision: 1,
        panes: vec![pane],
        ..View::empty(scope.clone())
    }];
    app.workspace_model.agents.push(agent);
    app.status = None;

    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.notification_ui.session_activation, Some(session));
    assert!(app.status.is_none());
    let generation = app.notification_ui.activation_generation;
    drop(app.update_notifications(Action::SessionActivationExpired {
        session,
        generation,
    }));
    assert!(app.notification_ui.session_activation.is_none());
    assert!(
        app.status.is_some(),
        "the person is told why nothing opened"
    );

    app.acknowledge_view_edit(scope, None);
    drop(app.retry_notification_activation());
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

/// What a closed chat had not sent returns with the pane its alert opens,
/// also once the person has taken the chat over from its automation.
#[test]
fn an_alert_that_reopens_a_closed_chat_brings_back_what_it_had_not_sent() {
    use crate::workspace_model::views::{Pane, View};
    let (mut app, mut agent) = scheduled_attention_fixture();
    let console = agent.console.take().unwrap();
    let session = crate::chat::Session {
        native_continuity: Default::default(),
        id: TerminalId::new(),
        proof: console.continuity.live_proof(),
        terminal: None,
        owned_codex_listener: None,
        launch: crate::chat::Launch {
            provider: agent.spec.provider,
            session_id: None,
            recipe: console.launch,
            draft_model: None,
        },
    };
    agent.origin = crate::agent_execution::Origin::User;
    agent.spec.surface = crate::agent_execution::Surface::Chat;
    agent.session = Some(crate::agent_execution::HostedSession::Chat(session.clone()));
    let card = CardId::from_uuid(agent.id.as_uuid());
    let mut saved = CardState {
        id: card,
        generation: 0,
        title: "Scheduled agent".into(),
        width_fraction: 0.5,
        existence: Existence::Open,
        kind: CardKind::Chat(session.clone()),
    };
    let pane = Pane::from_card(&saved, Some(agent.spec.target.directory.clone())).unwrap();
    saved.existence = super::super::project_ui::removed_existence("closed by user");
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(saved);
    durable.kept_chat_drafts.insert(
        card,
        crate::model::KeptChatDraft {
            text: "still writing".into(),
            closed_at_unix_ms: unix_millis(),
            ..Default::default()
        },
    );
    app.workspace_model.views = vec![View {
        revision: 1,
        panes: vec![pane],
        ..View::empty(agent.placement.clone())
    }];
    app.acknowledge_view_edit(agent.placement.clone(), None);
    app.workspace_model.agents.push(agent);

    drop(app.update_notifications(Action::Activated(Target::Session(session.id))));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(!app.durable.kept_chat_drafts.contains_key(&card));
    assert_eq!(app.draft_to_keep(card, None).text, "still writing");
}

/// An agent moved to another project's channel than the one it works in
/// opens where it is shown (#6630).
#[test]
fn scheduled_attention_opens_an_agent_shown_in_another_projects_channel() {
    let (mut app, mut agent) = scheduled_attention_fixture();
    agent.spec.target.repository = "/other".into();
    let session = activation_session(&agent).unwrap().id();
    let card = CardId::from_uuid(agent.id.as_uuid());
    app.workspace_model.agents.push(agent.clone());
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    app.complete_automation_pane_open_for_test(card);
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.durable.active_channel, agent.channel());
}

#[test]
fn scheduled_attention_activation_rejects_missing_proof_ambiguous_owner_and_closed_scope() {
    let (mut app, agent) = scheduled_attention_fixture();
    let session = activation_session(&agent).unwrap().id();
    let mut missing = agent.clone();
    missing.console.as_mut().unwrap().continuity = TerminalContinuity::RelaunchAvailable {
        recipe: missing.console.as_ref().unwrap().launch.clone(),
        last_exit: None,
    };
    app.workspace_model.agents = vec![missing];
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.durable.cards.is_empty());
    let mut duplicate = agent.clone();
    duplicate.id = crate::model::AgentId::new();
    app.workspace_model.agents = vec![agent.clone(), duplicate];
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.durable.cards.is_empty());
    // Shown in a channel of a project that is closing: nowhere to open.
    // Working in another project than that one is no reason to refuse
    // (#6630); the closed project is.
    let mut elsewhere = agent;
    elsewhere.spec.target.repository = "/other".into();
    app.workspace_model.agents = vec![elsewhere];
    app.project_ui.closed.insert(PathBuf::from("/tmp"));
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.durable.cards.is_empty());
}

#[test]
fn missing_attention_target_does_not_scan_on_unrelated_wakes_and_expiry_is_fenced() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let first = TerminalId::new();
    drop(app.update_notifications(Action::Activated(Target::Session(first))));
    let first_generation = app.notification_ui.activation_generation;
    assert_eq!(app.notification_ui.activation_attempts, 1);
    for _ in 0..100 {
        drop(app.retry_notification_activation());
    }
    assert_eq!(app.notification_ui.activation_attempts, 1);
    let latest = TerminalId::new();
    drop(app.update_notifications(Action::Activated(Target::Session(latest))));
    drop(app.update_notifications(Action::SessionActivationExpired {
        session: first,
        generation: first_generation,
    }));
    assert_eq!(app.notification_ui.session_activation, Some(latest));
    let generation = app.notification_ui.activation_generation;
    drop(app.update_notifications(Action::SessionActivationExpired {
        session: latest,
        generation,
    }));
    assert!(app.notification_ui.session_activation.is_none());
}

#[test]
fn attention_activation_retries_when_its_project_arrives_without_card_membership_changes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let target = super::super::tests::terminal_card_state();
    let card = target.id;
    let session = card_session(&target).unwrap();
    let project = ProjectId::new();
    let channel = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(target);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: project,
        title: "Arriving project".into(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.workspace.focused().is_none());
    assert_eq!(app.notification_ui.session_activation, Some(session));
    let unchanged_cards = Arc::as_ptr(&app.durable);
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Project".into(),
        "/tmp".into(),
        Vec::new(),
        Vec::new(),
    ));
    assert_eq!(Arc::as_ptr(&app.durable), unchanged_cards);
    // Loaded inventory can change without touching pane membership. Drive
    // the actual semantic notification and common update postlude rather
    // than an unrelated attention-owner helper from the larger campaign.
    drop(app.update(Message::GitUi(crate::app::git_ui::Action::Changed)));
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert!(app.notification_ui.session_activation.is_none());
}

#[test]
fn attention_activation_waits_for_dialog_and_latest_target_wins() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let previous = app.workspace.focused();
    let card = super::super::tests::terminal_card_state();
    let session = card_session(&card).unwrap();
    let id = card.id;
    Arc::make_mut(&mut app.durable).cards.push(card);
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.settings_ui.reset_confirm = true;
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.workspace.focused(), previous);
    assert_eq!(app.notification_ui.session_activation, Some(session));
    let generation = app.notification_ui.activation_generation;
    drop(app.update_notifications(Action::SessionActivationExpired {
        session,
        generation,
    }));
    assert_eq!(
        app.notification_ui.session_activation,
        Some(session),
        "a long dialog must retain an existing actor's focus request"
    );
    app.settings_ui.reset_confirm = false;
    drop(app.retry_notification_activation());
    assert_eq!(app.workspace.focused(), Some(id));
    assert!(app.notification_ui.session_activation.is_none());
    let missing = TerminalId::new();
    drop(app.update_notifications(Action::Activated(Target::Session(missing))));
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert!(app.notification_ui.session_activation.is_none());
    assert_eq!(app.workspace.focused(), Some(id));
}

#[test]
fn activation_selects_the_owning_channel_and_exact_pane() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let target = super::super::tests::terminal_card_state();
    let card = target.id;
    let session = card_session(&target).unwrap();
    let project = ProjectId::new();
    let channel = ChannelId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "Fixture".into(),
        "/tmp".into(),
        Vec::new(),
        Vec::new(),
    ));
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(target);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: project,
        title: "Target".into(),
        ordinal: 1,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    drop(app.update_notifications(Action::Activated(Target::Session(session))));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(app.workspace.focused(), Some(card));
    let count = app.durable.cards.len();
    drop(app.update_notifications(Action::Activated(Target::Session(TerminalId::new()))));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(app.workspace.focused(), Some(card));
    assert_eq!(
        app.durable.cards.len(),
        count,
        "missing targets cannot invent replacement sessions"
    );
}
fn lifecycle_notice_fixture() -> (Cagents, uuid::Uuid, u64, uuid::Uuid) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let proof = HostSessionProof {
        host_session_id: crate::model::HostSessionId::new("lifecycle-fixture"),
        boot_id: crate::model::BootId::new("lifecycle-fixture"),
        host_incarnation: crate::model::HostIncarnation::new("lifecycle-fixture"),
    };
    drop(app.update_notifications(Action::HostBound(proof)));
    let id = uuid::Uuid::new_v4();
    let sequence = 42;
    let notice = uuid::Uuid::new_v4();
    app.notification_ui
        .snapshot
        .notices
        .push(crate::notifications::Notice {
            id: notice,
            delivered: true,
            acknowledged: false,
            window: None,
            event: crate::notifications::Event {
                target: Target::Automation { id, sequence },
                source_session: None,
                provider: None,
                directory: None,
                destination: None,
                content: None,
                evidence: crate::notifications::Evidence {
                    key: format!("automation:{id}:lifecycle:{sequence}"),
                    kind: crate::notifications::Kind::AutomationBlocked,
                },
            },
        });
    (app, id, sequence, notice)
}

fn exact_notice_page(id: uuid::Uuid, sequence: u64) -> crate::automations::LifecyclePage {
    crate::automations::LifecyclePage {
        events: vec![crate::automations::LifecycleEvent {
            automation: id,
            sequence,
            revision: 3,
            occurred_ms: 600,
            cause: crate::automations::LifecycleCause::PrecheckInterrupted,
            actor: crate::automations::LifecycleActor::System,
            enabled: false,
            blocked: true,
            firing: None,
        }],
        next: None,
        earlier_events_unavailable: false,
    }
}

#[test]
fn a_pause_notice_opens_its_automation_and_ends_once_that_is_shown() {
    for available in [true, false] {
        let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
        let original = app.durable.cards.clone();
        // Drop, never poll, the real Task: these are typed completion and
        // routing tests, not daemon/RPC/native execution evidence.
        drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
        assert_eq!(
            app.durable.cards, original,
            "read happens before utility/state opening"
        );
        let generation = app
            .notification_ui
            .lifecycle_activation
            .as_ref()
            .unwrap()
            .generation;
        drop(app.update_notifications(Action::LifecycleResolved {
            generation,
            result: if available {
                Ok(exact_notice_page(id, sequence))
            } else {
                Err(LifecycleReadError::Unavailable)
            },
        }));
        assert!(
            app.durable
                .cards
                .iter()
                .any(|card| card.kind == CardKind::Automations && card.existence.is_open())
        );
        assert!(matches!(
            app.card_state(app.workspace.focused().unwrap())
                .unwrap()
                .kind,
            CardKind::Automations
        ));
        assert!(app.notification_ui.lifecycle_activation.is_none());
        assert!(!app.notification_ui.acknowledged_for_test(notice));
        assert_eq!(app.notification_ui.snapshot.notices.len(), 1);
        assert!(!app.notification_ui.snapshot.notices[0].acknowledged);
        assert_eq!(
            app.durable
                .cards
                .iter()
                .filter(|c| matches!(c.kind, CardKind::Chat(_) | CardKind::Terminal(_)))
                .count(),
            original
                .iter()
                .filter(|c| matches!(c.kind, CardKind::Chat(_) | CardKind::Terminal(_)))
                .count()
        );
        super::activation_tests::show_automation(&mut app, id);
        assert!(app.notification_ui.acknowledged_for_test(notice));
    }
}

/// What an automation waits for is on its own page, not in the lifecycle
/// entry that happens to be its newest.
#[test]
fn a_notice_that_paused_nothing_opens_the_automation() {
    let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
    drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
    let generation = app.notification_ui.lifecycle_read.unwrap();
    let mut page = exact_notice_page(id, sequence);
    page.events[0].cause = crate::automations::LifecycleCause::Enabled;
    page.events[0].actor = crate::automations::LifecycleActor::UserManagement;
    page.events[0].enabled = true;
    page.events[0].blocked = false;
    drop(app.update_notifications(Action::LifecycleResolved {
        generation,
        result: Ok(page),
    }));
    assert!(
        app.durable
            .cards
            .iter()
            .any(|card| card.kind == CardKind::Automations && card.existence.is_open())
    );
    // Seeing the automation is seeing what it waits for.
    super::activation_tests::show_automation(&mut app, id);
    assert!(app.notification_ui.acknowledged_for_test(notice));
}

#[test]
fn lifecycle_notice_does_not_open_over_dirty_modal_or_changed_backend_and_old_generation() {
    for changed in [
        "modal",
        "draft",
        "registry",
        "host",
        "workspace",
        "update",
        "close",
    ] {
        let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
        drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
        let generation = app
            .notification_ui
            .lifecycle_activation
            .as_ref()
            .unwrap()
            .generation;
        match changed {
            "modal" => app.settings_ui.reset_confirm = true,
            "draft" => {
                drop(app.update_automation_ui(crate::automation_ui::Action::New));
            }
            "registry" => app.workspace_model.identity = uuid::Uuid::new_v4(),
            "host" => {
                let mut proof = app.notification_ui.host.clone().unwrap();
                proof.host_incarnation = crate::model::HostIncarnation::new("replacement");
                drop(app.update_notifications(Action::HostBound(proof)));
            }
            "workspace" => {
                let mut workspace = (*app.durable).clone();
                workspace.generation += 1;
                app.durable = Arc::new(workspace);
            }
            "update" => app.window_exit.update_prepared = true,
            "close" => {
                app.workspace
                    .request_close(app.workspace.focused().unwrap())
                    .unwrap();
                assert!(app.workspace.pending_close().is_some());
            }
            _ => unreachable!(),
        }
        let cards = app.durable.cards.clone();
        let focused = app.workspace.focused();
        drop(app.update_notifications(Action::LifecycleResolved {
            generation,
            result: Ok(exact_notice_page(id, sequence)),
        }));
        assert_eq!(
            app.durable.cards, cards,
            "late reply mounted a utility after {changed}"
        );
        assert_eq!(app.workspace.focused(), focused);
        assert!(!app.notification_ui.acknowledged_for_test(notice));
        if changed == "draft" {
            assert!(app.automation_ui.has_draft());
        }
    }
    let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
    app.settings_ui.reset_confirm = true;
    let cards = app.durable.cards.clone();
    drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
    assert!(app.notification_ui.lifecycle_activation.is_none());
    assert_eq!(app.durable.cards, cards);
    app.settings_ui.reset_confirm = false;
    drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
    let first = app
        .notification_ui
        .lifecycle_activation
        .as_ref()
        .unwrap()
        .generation;
    drop(
        app.update_notifications(Action::Activated(Target::Automation {
            id,
            sequence: sequence + 1,
        })),
    );
    assert!(app.notification_ui.lifecycle_activation.is_none());
    assert_eq!(app.notification_ui.lifecycle_read, Some(first));
    drop(app.update_notifications(Action::LifecycleResolved {
        generation: first,
        result: Ok(exact_notice_page(id, sequence)),
    }));
    assert!(app.notification_ui.lifecycle_activation.is_none());
    assert!(app.notification_ui.lifecycle_read.is_none());
    assert_eq!(app.durable.cards, cards);
    assert!(!app.notification_ui.acknowledged_for_test(notice));
}
#[test]
fn a_stale_lifecycle_refusal_does_not_replace_the_current_notice() {
    for changed_host in [false, true] {
        let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
        drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
        let generation = app.notification_ui.lifecycle_read.unwrap();
        let cards = app.durable.cards.clone();
        if changed_host {
            let mut replacement = app.notification_ui.host.clone().unwrap();
            replacement.host_incarnation = crate::model::HostIncarnation::new("new backend");
            drop(app.update_notifications(Action::HostBound(replacement)));
        }
        app.status = Some(TransientNotice::success(
            Raised::Background,
            "Current action completed",
        ));
        let refusal = Failure::permission_denied(
            &crate::control::ControlError::Remote {
                code: crate::terminal_ipc::ProtocolErrorCode::PermissionDenied,
                message: "Synthetic stale authority refusal".into(),
                retryable: false,
            },
            Activity::ViewLifecycle,
            true,
        )
        .unwrap();
        drop(app.update_notifications(Action::LifecycleResolved {
            generation: if changed_host {
                generation
            } else {
                generation + 1
            },
            result: Err(LifecycleReadError::Refused(refusal)),
        }));
        assert_eq!(
            app.status.as_ref().unwrap().message,
            "Current action completed"
        );
        assert_eq!(app.durable.cards, cards);
        assert!(!app.notification_ui.acknowledged_for_test(notice));
    }
}

#[test]
fn lifecycle_activation_churn_keeps_one_actual_read_until_its_matching_completion() {
    let (mut app, id, sequence, notice) = lifecycle_notice_fixture();
    let cards = app.durable.cards.clone();
    drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
    let first = app.notification_ui.lifecycle_read.unwrap();
    for offset in 0..64 {
        drop(
            app.update_notifications(Action::Activated(Target::Automation {
                id: if offset % 2 == 0 {
                    id
                } else {
                    uuid::Uuid::new_v4()
                },
                sequence: sequence + offset,
            })),
        );
        assert_eq!(app.notification_ui.lifecycle_read, Some(first));
        assert!(app.notification_ui.lifecycle_activation.is_none());
    }
    let mut replacement = app.notification_ui.host.clone().unwrap();
    replacement.host_incarnation = crate::model::HostIncarnation::new("new backend");
    drop(app.update_notifications(Action::HostBound(replacement)));
    assert_eq!(app.notification_ui.lifecycle_read, Some(first));
    drop(app.update_notifications(Action::LifecycleResolved {
        generation: first + 1,
        result: Err(LifecycleReadError::Unavailable),
    }));
    assert_eq!(app.notification_ui.lifecycle_read, Some(first));
    drop(app.update_notifications(Action::LifecycleResolved {
        generation: first,
        result: Ok(exact_notice_page(id, sequence)),
    }));
    assert!(app.notification_ui.lifecycle_read.is_none());
    assert_eq!(app.durable.cards, cards);
    assert!(!app.notification_ui.acknowledged_for_test(notice));
    drop(app.update_notifications(Action::Activated(Target::Automation { id, sequence })));
    let retry = app.notification_ui.lifecycle_read.unwrap();
    assert_ne!(retry, first);
    assert_eq!(
        app.notification_ui
            .lifecycle_activation
            .as_ref()
            .unwrap()
            .generation,
        retry
    );
    drop(app.update_notifications(Action::LifecycleResolved {
        generation: first,
        result: Err(LifecycleReadError::Unavailable),
    }));
    assert_eq!(app.notification_ui.lifecycle_read, Some(retry));
    drop(app.update_notifications(Action::LifecycleResolved {
        generation: retry,
        result: Ok(exact_notice_page(id, sequence)),
    }));
    assert!(app.notification_ui.lifecycle_read.is_none());
    assert!(
        app.durable
            .cards
            .iter()
            .any(|card| card.kind == CardKind::Automations)
    );
    assert!(!app.notification_ui.acknowledged_for_test(notice));
}

/// A window that works with a device asks this computer's desktop for the
/// device's notices, and only ever changes this computer's settings.
#[test]
fn a_device_window_opens_its_devices_notices_and_keeps_its_settings_here() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_NOTICES";
    const TEST: &str = "app::notification_ui::tests::a_device_window_opens_its_devices_notices_and_keeps_its_settings_here";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_RUNTIME_DIR", &runtime)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    crate::device::save(crate::device::Device {
        name: "build-host".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("build-host")).unwrap();
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.notification_ui.device_desktop = Some(device_desktop::DeviceDesktop::idle_for_test());

    let quiet = Preferences {
        success: false,
        ..Default::default()
    };
    app.notification_ui.preferences(quiet);
    assert_eq!(app.notification_ui.pending_preferences(), None);
    let desktop = app.notification_ui.device_desktop.as_ref().unwrap();
    assert_eq!(desktop.preferences_for_test(), quiet);

    drop(app.update_notifications(Action::DeviceNoticesAppear(
        device_desktop::Place::DeviceOutdated,
    )));
    let explained = app.notification_ui.device_explanation().unwrap();
    assert!(
        explained.contains("`cagents device update build-host`"),
        "{explained}"
    );

    let session = TerminalId::new();
    let notice = crate::notifications::Notice {
        id: uuid::Uuid::new_v4(),
        event: crate::notifications::Event::session(
            session,
            Provider::Codex,
            "/srv/project".into(),
            crate::notifications::Evidence {
                key: "asks".into(),
                kind: crate::notifications::Kind::Waiting,
            },
        ),
        delivered: true,
        acknowledged: false,
        window: None,
    };
    let id = notice.id;
    drop(app.update_notifications(Action::Snapshot(Snapshot {
        notices: vec![notice],
        diagnostic: None,
    })));
    app.status = None;
    drop(app.open_device_notice(id, None));
    assert_eq!(app.notification_ui.session_activation, Some(session));
    assert!(app.status.is_none());

    app.notification_ui.session_activation = None;
    drop(app.open_device_notice(uuid::Uuid::new_v4(), None));
    assert_eq!(app.notification_ui.session_activation, None);
    assert!(app.status.is_some(), "a click that opens nothing says so");
}
