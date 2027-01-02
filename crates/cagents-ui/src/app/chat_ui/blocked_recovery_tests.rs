use super::tests::{
    KNOWN_THREAD, answer_local_fresh_record, answer_start, chat_runtime, chat_runtime_attempt,
    chat_runtime_mut, fresh_close_answer, fresh_close_request, live_chat,
};
use super::*;
use crate::app::chat_ui::test_support::{a11y_nodes, operated};
use iced_accessibility::{
    A11yTree,
    accesskit::{Action as A11yAction, ActionRequest, NodeId, Role, TreeId},
};

/// Dispatch the real accessibility action from the rendered control, rather
/// than accepting a label on a disabled or unrelated widget as recovery.
/// Lays `element` out `width` wide and, with `click`, presses the one
/// enabled button of that name, returning what it published.
pub(super) fn frame(
    element: Element<'_, Message>,
    width: f32,
    click: Option<&str>,
) -> (A11yTree, Vec<Message>) {
    use iced::{
        Size,
        advanced::clipboard,
        mouse,
        runtime::user_interface::{Cache, UserInterface},
    };
    let mut renderer = crate::app::tests::headless_renderer();
    let mut ui = UserInterface::build(
        element,
        Size::new(width, 800.0),
        Cache::default(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    ui.update(
        &[],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    ui.draw(
        &mut renderer,
        &cosmic::theme::active(),
        &iced::advanced::renderer::Style::default(),
        mouse::Cursor::Unavailable,
    );
    let tree = ui.a11y_nodes(mouse::Cursor::Unavailable);
    if let Some(label) = click {
        let matches = a11y_nodes(&tree)
            .filter(|node| {
                node.node().role() == Role::Button
                    && node.node().label() == Some(label)
                    && !node.node().is_disabled()
                    && !node.node().is_hidden()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            matches.len(),
            1,
            "one enabled recovery action: {label}; nodes: {:?}",
            a11y_nodes(&tree)
                .filter(|node| node.node().role() == Role::Button)
                .map(|node| (
                    node.node().label(),
                    node.node().is_disabled(),
                    node.node().is_hidden(),
                    node.node().bounds()
                ))
                .collect::<Vec<_>>()
        );
        let target_node = NodeId::from(matches[0].id().clone());
        let event = iced::Event::A11y(
            iced::advanced::widget::Id::from(u128::from(target_node.0) as u64),
            ActionRequest {
                action: A11yAction::Click,
                target_tree: TreeId::ROOT,
                target_node,
                data: None,
            },
        );
        let (_, statuses) = ui.update(
            &[event],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert_eq!(statuses, [iced::event::Status::Captured]);
        assert_eq!(messages.len(), 1, "the enabled action actually dispatches");
    }
    (tree, messages)
}

fn labels(tree: &A11yTree) -> Vec<&str> {
    a11y_nodes(tree)
        .filter_map(|node| node.node().label())
        .collect()
}

pub(in crate::app) fn blocked_app(
    named: bool,
    valid_recipe: bool,
    runtime: bool,
) -> (Cagents, CardId) {
    blocked_app_with(
        named,
        valid_recipe,
        runtime,
        blocked_recovery::Reopen::Unproven,
    )
}

fn blocked_app_with(
    named: bool,
    valid_recipe: bool,
    runtime: bool,
    reopen: blocked_recovery::Reopen,
) -> (Cagents, CardId) {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = live_chat(&mut app, named.then_some(KNOWN_THREAD));
    let target = chat_runtime(&app, card).target;
    let mut source = chat_runtime(&app, card).session.clone();
    if !valid_recipe {
        source.launch.recipe.arguments = vec!["--resume".into(), "wrong-thread".into()];
    }
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
    let view = app.chat_runtime_mut(target).unwrap();
    view.session = source.clone();
    view.start_blocked = Some(reopen);
    let refusal = match reopen {
        blocked_recovery::Reopen::RecheckOwner => {
            chat::unproven_owner_refusal(Provider::Codex, chat::Unproven::Unread)
        }
        blocked_recovery::Reopen::AfterRestart => {
            chat::unproven_owner_refusal(Provider::Codex, chat::Unproven::Untraceable)
        }
        _ => "Daemon proof changed".to_owned(),
    };
    let refusal = refusal.as_str();
    view.error = Some(refusal.into());
    view.replace_draft(text_editor::Content::with_text("Keep this unsent note."));
    if !runtime {
        app.chat_forget(card);
        app.cards.insert(card, CardRuntime::Failed(refusal.into()));
        app.chat_ui.blocked_starts.insert(
            card,
            blocked_recovery::BlockedStart {
                source,
                reopen,
                liveness: Default::default(),
            },
        );
    }
    (app, card)
}

#[test]
fn blocked_recovery_actions_are_enabled_and_dispatch_for_every_settled_surface() {
    for width in [900.0, 1200.0] {
        for runtime in [false, true] {
            for (named, valid_recipe) in [(true, true), (true, false), (false, true)] {
                let (mut app, card) = blocked_app(named, valid_recipe, runtime);
                app.workspace.resize_viewport(width);
                // A blocked, connected, non-exited publication needs recovery
                // too; the generic stopped/transport predicates are insufficient.
                if runtime {
                    let target = chat_runtime(&app, card).target;
                    let view = app.chat_runtime_mut(target).unwrap();
                    view.disconnected = false;
                    let snapshot = Arc::make_mut(&mut view.snapshot);
                    snapshot.exited = false;
                    snapshot.history_loading = true;
                    snapshot.read_only_reason = Some("Saved history is read-only".into());
                }
                let fresh = named && valid_recipe;
                assert_eq!(app.chat_offers_fresh_conversation(card), fresh);
                let close_label = if runtime { "Close" } else { "Close Chat" };
                let (_, close) = frame(app.card_view(card, true, false), width, Some(close_label));
                assert!(matches!(close.as_slice(), [Message::CloseCard(id)] if *id == card));
                if fresh {
                    // History loading cannot make all recovery disappear: Close
                    // is independent of optional body loading. Fresh may wait.
                    if runtime {
                        let target = chat_runtime(&app, card).target;
                        Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
                            .history_loading = false;
                    }
                    let (_, mut messages) = frame(
                        app.card_view(card, true, false),
                        width,
                        Some("Start a new chat"),
                    );
                    let message = messages.pop().unwrap();
                    assert!(
                        matches!(&message, Message::ChatUi(Action::StartFresh(id)) if *id == card)
                    );
                    drop(app.update(message));
                    assert!(matches!(
                        app.chat_ui.phases.get(&card),
                        Some(Phase::Closing {
                            restart: Some(_),
                            ..
                        })
                    ));
                    assert!(
                        app.chat_ui.attempt(card).is_none(),
                        "no start before checked Close"
                    );
                } else {
                    let (tree, _) = frame(app.card_view(card, true, false), width, None);
                    assert!(!labels(&tree).contains(&"Start a new chat"));
                    assert!(labels(&tree).contains(&blocked_recovery::CLOSE_GUIDANCE));
                    drop(app.handle_chat_ui(Action::StartFresh(card)));
                    assert!(!app.chat_start_pending(card));
                }
            }
        }
    }
}

/// A blocked failed card leads with Start a new conversation, and neither of
/// its actions can be pressed while Close is checking the source.
#[test]
fn blocked_failed_card_leads_with_fresh_and_disables_it_while_closing() {
    let buttons = |tree: &A11yTree| {
        let mut buttons = a11y_nodes(tree)
            .filter(|node| node.node().role() == Role::Button && !node.node().is_hidden())
            .filter_map(|node| {
                let label = node.node().label()?;
                (label == "Start a new chat"
                    || label == "Close Chat"
                    || label.starts_with("Try again"))
                .then(|| {
                    (
                        label.to_owned(),
                        node.node().is_disabled(),
                        node.node().bounds().map_or(0.0, |bounds| bounds.x0),
                    )
                })
            })
            .collect::<Vec<_>>();
        buttons.sort_by(|a, b| a.2.total_cmp(&b.2));
        buttons
            .into_iter()
            .map(|(label, disabled, _)| (label, disabled))
            .collect::<Vec<_>>()
    };
    let (mut app, card) = blocked_app(true, true, false);
    assert!(app.chat_offers_fresh_conversation(card));
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert_eq!(
        buttons(&tree),
        [
            ("Start a new chat".to_owned(), false),
            ("Close Chat".to_owned(), false)
        ],
        "Fresh leads, Close follows, and no Try again is offered"
    );
    app.terminal_close_state.completed_release = Some(card);
    assert!(app.terminal_close_in_progress(card));
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert_eq!(
        buttons(&tree),
        [
            ("Start a new chat".to_owned(), true),
            ("Close Chat".to_owned(), true)
        ],
        "Close owns the card until it settles"
    );
}

#[test]
fn blocked_recovery_keeps_permanent_diagnostics_only_under_details() {
    use iced::futures::StreamExt;
    let _context = text_copy::isolated_context();
    for raw in [
        "Daemon proof changed",
        "The saved conversation could not be reopened yet, so nothing was restarted or resent. Retained actor requires completed retirement",
    ] {
        let (mut app, card) = blocked_app(true, true, false);
        app.cards.insert(card, CardRuntime::Failed(raw.into()));
        let source = app.chat_return_session(card).unwrap();
        let (tree, mut details) = frame(app.card_view(card, true, false), 900.0, Some("Details"));
        assert!(labels(&tree).contains(&blocked_recovery::HEADLINE));
        assert!(
            !labels(&tree).contains(&raw),
            "collapsed primary must be plain"
        );
        drop(app.update(details.pop().unwrap()));
        let (tree, mut copy) = frame(
            app.card_view(card, true, false),
            900.0,
            Some("Copy details"),
        );
        assert!(labels(&tree).contains(&raw), "exact original is disclosed");
        let task = app.update(copy.pop().unwrap());
        assert_eq!(super::tests::answer_text_write(&mut app, task, Ok(())), raw);
        let logged = app.notices.entries.iter().map(|entry| &entry.notice);
        assert!(
            app.status
                .iter()
                .chain(logged)
                .any(|notice| notice.message == "Copied details")
        );

        // Same native id, different launch is a different source. Neither a
        // stale Copy nor expanded state is inherited by that replacement.
        let mut changed = source.clone();
        changed
            .launch
            .recipe
            .environment
            .insert("CHANGED".into(), "1".into());
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(changed);
        assert!(app.blocked_details_source(card).is_none());
        let task = app.handle_chat_ui(Action::CopyBlockedDetails(card, Box::new(source)));
        let effects = iced::runtime::task::into_stream(task)
            .map(|stream| iced::futures::executor::block_on(stream.collect::<Vec<_>>()))
            .unwrap_or_default();
        assert!(
            effects
                .iter()
                .all(|effect| !matches!(effect, iced::runtime::Action::Clipboard(_))),
            "a refused stale Copy cannot write the clipboard"
        );
    }
}

#[test]
fn blocked_fresh_keeps_source_and_draft_until_checked_close_and_rejects_stale_metadata() {
    for runtime in [false, true] {
        let (mut app, card) = blocked_app(true, true, runtime);
        let original = app.chat_return_session(card).unwrap();
        drop(app.handle_chat_ui(Action::StartFresh(card)));
        let first = fresh_close_request(&app, card);
        drop(app.handle_chat_ui(Action::StartFresh(card)));
        assert_eq!(
            fresh_close_request(&app, card),
            first,
            "no duplicate cleanup"
        );
        drop(app.handle_chat_ui(fresh_close_answer(
            first.clone(),
            Err("checked retirement refused".into()),
        )));
        assert_eq!(app.chat_return_session(card), Some(original.clone()));
        assert!(!app.chat_start_pending(card));
        if runtime {
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "Keep this unsent note."
            );
        } else {
            assert_eq!(app.chat_ui.drafts[&card], "Keep this unsent note.");
        }
        assert!(app.chat_offers_fresh_conversation(card));
        drop(app.handle_chat_ui(Action::StartFresh(card)));
        let second = fresh_close_request(&app, card);
        assert_ne!(first.0, second.0);
        drop(app.handle_chat_ui(fresh_close_answer(first, Ok(()))));
        assert_eq!(fresh_close_request(&app, card), second);
        let mut changed = second.2.clone();
        changed
            .launch
            .recipe
            .environment
            .insert("CHANGED".into(), "1".into());
        assert_eq!(changed.id, original.id);
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(changed.clone());
        drop(app.handle_chat_ui(fresh_close_answer(second, Ok(()))));
        assert!(app.chat_ui.attempt(card).is_none());
        assert!(!app.chat_start_pending(card));
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(changed));
        let (tree, _) = frame(app.card_view(card, true, false), 900.0, None);
        assert!(
            !labels(&tree).contains(&"Start a new chat"),
            "the shared policy must remove a stale enabled offer"
        );
        if runtime {
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "Keep this unsent note."
            );
        } else {
            assert_eq!(app.chat_ui.drafts[&card], "Keep this unsent note.");
        }
    }
}

/// A private pane asks the daemon to record its new draft only once the
/// stopped conversation is closed and every check for a new conversation has
/// passed, then shows the recorded draft, or says why the daemon refused.
#[test]
fn local_fresh_records_its_draft_before_showing_it_and_keeps_the_composer() {
    for (refused, reopening) in [(false, false), (true, false), (false, true)] {
        let (mut app, card) = blocked_app(true, true, true);
        app.retain_local_pane(card);
        assert!(app.pane_is_private(card));
        drop(app.begin_fresh_conversation(card));
        let closed = fresh_close_request(&app, card);
        drop(app.handle_chat_ui(fresh_close_answer(closed.clone(), Ok(()))));
        // The stopped conversation stays shown while the daemon records it.
        let (target, source, requested) = fresh_close_request(&app, card);
        assert_ne!(target, closed.0);
        assert_eq!(requested, closed.2);
        assert!(app.chat_ui.attempt(card).is_none());
        let draft = chat::Session {
            id: TerminalId::new(),
            ..source.fresh_start().unwrap()
        };
        let refusal = "This chat is still starting or running.";
        let result = if refused {
            Err(refusal.to_owned())
        } else {
            Ok(draft.id)
        };
        let recorded = |target| {
            Action::LocalFreshRecorded(
                target,
                Box::new(source.clone()),
                Box::new(requested.clone()),
                result.clone(),
            )
        };
        // A late answer to an earlier operation cannot install it.
        drop(app.handle_chat_ui(recorded(closed.0)));
        assert_eq!(fresh_close_request(&app, card).0, target);
        if reopening {
            app.set_workspace_reopening(Some(
                crate::app::shared_views::WorkspaceReopening::Unverified,
            ));
            drop(app.handle_chat_ui(recorded(target)));
            assert_eq!(fresh_close_request(&app, card).0, target);
            assert_eq!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(requested.clone())
            );
            app.set_workspace_reopening(None);
            drop(app.resume_workspace_chat_transitions());
        } else {
            drop(app.handle_chat_ui(recorded(target)));
        }
        if refused {
            assert!(!app.chat_ui.phases.contains_key(&card));
            assert_eq!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(requested)
            );
            let runtime = chat_runtime(&app, card);
            assert_eq!(runtime.composer.text(), "Keep this unsent note.");
            assert_eq!(runtime.composer_note(), Some(refusal));
            assert!(app.chat_offers_fresh_conversation(card));
        } else {
            assert_eq!(
                app.card_state(card).unwrap().kind,
                CardKind::Chat(draft.clone())
            );
            assert_eq!(app.chat_ui.attempt(card).unwrap().session, draft);
            assert_eq!(app.chat_ui.drafts[&card], "Keep this unsent note.");
        }
    }
}

/// Closing a private pane while the daemon records its new draft leaves the
/// late answer nothing to show.
#[test]
fn a_private_pane_closed_while_recording_its_new_draft_ignores_the_answer() {
    let (mut app, card) = blocked_app(true, true, true);
    app.retain_local_pane(card);
    drop(app.begin_fresh_conversation(card));
    let closed = fresh_close_request(&app, card);
    drop(app.handle_chat_ui(fresh_close_answer(closed, Ok(()))));
    let (target, source, requested) = fresh_close_request(&app, card);
    drop(app.update(Message::CloseCard(card)));
    let (_, mut discard) = frame(app.chat_close_dialog(), 900.0, Some("Discard"));
    drop(app.update(discard.pop().unwrap()));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    let draft = source.fresh_start().unwrap();
    drop(app.handle_chat_ui(Action::LocalFreshRecorded(
        target,
        Box::new(source),
        Box::new(requested),
        Ok(TerminalId::new()),
    )));
    assert!(app.chat_ui.attempt(card).is_none());
    assert!(!app.card_state(card).is_some_and(|state| {
        state.existence.is_open()
            && matches!(&state.kind, CardKind::Chat(shown) if shown.launch == draft.launch)
    }));
}

/// A stopped conversation in a shared channel pane, as every window shows it.
fn shared_blocked_app() -> (Cagents, CardId) {
    shared_blocked_app_with_runtime(true)
}

fn shared_blocked_app_with_runtime(runtime: bool) -> (Cagents, CardId) {
    use crate::model::{ChannelId, ProjectChannel, ProjectId};
    use crate::workspace_model::views::{Pane, Scope, View};

    let (mut app, card) = blocked_app(true, true, runtime);
    let channel = ChannelId::new();
    Arc::make_mut(&mut app.durable).channels = vec![ProjectChannel {
        id: channel,
        project_id: ProjectId::new(),
        title: "Shared chat".into(),
        title_source: Default::default(),
        ordinal: 0,
        shared: true,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    }];
    Arc::make_mut(&mut app.durable).active_channel = Some(channel);
    let pane = Pane::from_card(app.card_state(card).unwrap(), None).unwrap();
    let scope = Scope::Channel(channel);
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.workspace_model.views = vec![View {
        scope: scope.clone(),
        revision: 1,
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
        panes: vec![pane.clone()],
    }];
    app.shared_views.initialize(scope, vec![pane]);
    (app, card)
}

#[test]
fn failed_pane_explains_why_fresh_waits_for_its_first_registry() {
    let (mut app, card) = shared_blocked_app_with_runtime(false);
    let model = std::mem::take(&mut app.workspace_model);
    app.shared_views = Default::default();

    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert!(labels(&tree).contains(&WAITING_FOR_WORKSPACE));
    for (label, disabled) in [("Start a new chat", true), ("Close Chat", false)] {
        assert!(a11y_nodes(&tree).any(|node| {
            node.node().role() == Role::Button
                && node.node().label() == Some(label)
                && node.node().is_disabled() == disabled
                && !node.node().is_hidden()
        }));
    }

    app.workspace_model = model;
    let (tree, messages) = frame(
        app.card_view(card, true, false),
        1200.0,
        Some("Start a new chat"),
    );
    assert!(!labels(&tree).contains(&WAITING_FOR_WORKSPACE));
    assert!(
        matches!(messages.as_slice(), [Message::ChatUi(Action::StartFresh(id))] if *id == card)
    );
}

#[test]
fn fresh_start_waits_for_the_first_registry_in_a_scoped_pane() {
    for channel in [true, false] {
        let (mut app, card) = shared_blocked_app();
        let model = std::mem::take(&mut app.workspace_model);
        app.shared_views = Default::default();
        if !channel {
            let durable = Arc::make_mut(&mut app.durable);
            durable.channels.clear();
            durable.active_channel = None;
            let path = app
                .card_worktree(app.card_state(card).unwrap())
                .unwrap()
                .to_owned();
            app.sidebar_model
                .projects
                .push(crate::sidebar::SidebarProject::new(
                    crate::model::ProjectId::new(),
                    crate::repository::RepositoryId::new(),
                    "Worktree".into(),
                    path,
                    vec![],
                    vec![],
                ));
        }
        assert!(app.draft_start_scope(card).is_some());
        assert!(!app.pane_is_private(card));
        assert!(!app.pane_is_shared(card));
        assert!(!app.workspace_holds_chat_start(card));
        let source = app.chat_return_session(card).unwrap();

        let (_, mut messages) = frame(
            app.card_view(card, true, false),
            1200.0,
            Some("Start a new chat"),
        );
        drop(app.update(messages.pop().unwrap()));
        assert!(!app.chat_ui.phases.contains_key(&card));
        assert_eq!(app.chat_return_session(card), Some(source.clone()));
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer_note(), Some(WORKSPACE_HOLDS_START));
        assert_eq!(runtime.composer.text(), "Keep this unsent note.");

        // A second press can proceed after the window has a real registry.
        // The channel pane is listed there. The worktree pane still has no
        // view entry, so its draft must be recorded by the daemon first.
        app.workspace_model = model;
        if !channel {
            app.workspace_model.views.clear();
        }
        let (publisher, _requests) = crate::app::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        drop(app.handle_chat_ui(Action::StartFresh(card)));
        let closing = fresh_close_request(&app, card);
        drop(app.handle_chat_ui(fresh_close_answer(closing.clone(), Ok(()))));
        assert!(app.chat_ui.attempt(card).is_none());
        assert_eq!(app.chat_return_session(card), Some(source));
        if channel {
            assert!(app.chat_ui.fresh_starts.contains_key(&card));
        } else {
            assert_ne!(fresh_close_request(&app, card).0, closing.0);
            answer_local_fresh_record(&mut app, card);
            assert!(app.chat_ui.attempt(card).unwrap().session.is_unstarted());
        }
    }
}

fn shared_fresh_app(
    connected: bool,
) -> (
    Cagents,
    CardId,
    Option<crate::app::workspace_model_sync::TestModelRequests>,
) {
    let (mut app, card) = shared_blocked_app();
    let (publisher, requests) = crate::app::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    let requests = connected.then_some(requests);

    drop(app.handle_chat_ui(Action::StartFresh(card)));
    let closing = fresh_close_request(&app, card);
    drop(app.handle_chat_ui(fresh_close_answer(closing, Ok(()))));
    (app, card, requests)
}

/// Another window's Start a new conversation publishes a draft under the
/// pane's allocation. Returns the draft after this window projects it.
fn publish_peer_fresh(app: &mut Cagents, card: CardId) -> chat::Session {
    let CardKind::Chat(source) = app.workspace_model.views[0].panes[0].kind.clone() else {
        panic!("the shared pane holds a chat");
    };
    let fresh = source
        .fresh_start()
        .expect("a named conversation can start fresh");
    assert_eq!(fresh.id, source.id);
    let mut view = app.workspace_model.views[0].clone();
    view.revision += 1;
    view.panes[0].kind = CardKind::Chat(fresh.clone());
    app.workspace_model.views = vec![view];
    assert_eq!(app.workspace_model.views[0].panes[0].id, card);
    drop(app.reconcile_shared_views());
    fresh
}

#[test]
fn a_stopped_pane_follows_a_new_conversation_another_window_started() {
    let (mut app, card) = shared_blocked_app();
    assert!(app.chat_offers_fresh_conversation(card));
    let fresh = publish_peer_fresh(&mut app, card);
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(fresh.clone())
    );
    assert!(
        !matches!(app.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if runtime.session.launch.session_id.is_some()),
        "the refused conversation no longer stands in for the pane"
    );
    assert!(!app.chat_ui.blocked_starts.contains_key(&card));
    assert!(!app.chat_offers_fresh_conversation(card));
    // What the reader was composing opens in the new conversation.
    let kept = match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.composer.text(),
        _ => app.chat_ui.drafts[&card].clone(),
    };
    assert_eq!(kept, "Keep this unsent note.");
    assert!(!app.chat_ui.started_elsewhere.contains(&card));
    let notice = app.status.as_ref().unwrap();
    assert_eq!(
        notice.message,
        format!(
            "{} {}",
            blocked_recovery::REPLACED_ELSEWHERE,
            blocked_recovery::REPLACED_KEEPS_MESSAGE
        )
    );
    // Attaching the new conversation settles attach notices, not this one.
    assert!(notice.key.is_none());
}

/// Up asks for the last one first, and they come back in the order they waited.
#[test]
fn messages_on_their_way_back_open_in_the_conversation_that_replaces_theirs() {
    let (mut app, card) = shared_blocked_app();
    let target = chat_runtime(&app, card).target;
    let view = app.chat_runtime_mut(target).unwrap();
    let blocked = view.start_blocked.take();
    let handle = view.handle().unwrap().clone();
    super::tests::publish(&mut app, target, &handle, |snapshot| {
        snapshot.capabilities.queue_remove = true;
        snapshot.queued_messages = ["one", "two"]
            .map(|text| chat::QueuedMessage::new(text.into(), text.into()))
            .to_vec();
    });
    for _ in 0..2 {
        drop(app.handle_chat_ui(Action::TakeBackQueued(target, None)));
    }
    assert!(["one", "two"].map(|id| chat_runtime(&app, card).is_recalling(id)) == [true; 2]);
    app.chat_runtime_mut(target).unwrap().start_blocked = blocked;

    publish_peer_fresh(&mut app, card);
    let (kept, doubted) = match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => {
            (runtime.composer.text(), runtime.restored_waiting.clone())
        }
        _ => (
            app.chat_ui.drafts[&card].clone(),
            app.chat_ui.restored_draft_queues.get(&card).cloned(),
        ),
    };
    assert_eq!(kept.trim_end(), "one\ntwo\nKeep this unsent note.");
    assert_eq!(
        doubted.map(|notice| (notice.count, notice.delivery)),
        Some((2, RecoveredDelivery::Uncertain))
    );
}

#[test]
fn missing_claude_transcript_details_keep_retry_and_follow_the_exact_chat() {
    let (mut app, card) = blocked_app(true, true, true);
    let CardKind::Chat(source) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("the fixture must have a saved chat");
    };
    source.launch.provider = Provider::Claude;
    let source = source.clone();
    app.chat_ui.blocked_starts.remove(&card);
    let diagnostic = "/fixture/claude/projects/project/transcript.jsonl";
    app.cards.insert(
        card,
        CardRuntime::Failed(terminal_failure::Failure::ChatStart {
            source: Box::new(source.clone()),
            message: format!(
                "{}\n\n{diagnostic}",
                chat::failure::MISSING_CLAUDE_TRANSCRIPT
            ),
        }),
    );
    assert_eq!(app.blocked_details_text(card), Some(diagnostic));
    assert!(!app.chat_retry_blocked(card));
    let (_, clicks) = frame(app.chat_start_diagnostics(card), 520.0, Some("Details"));
    assert!(
        matches!(&clicks[..], [Message::ChatUi(Action::ToggleBlockedDetails(found, original))] if *found == card && **original == source)
    );
    for click in clicks {
        drop(app.update(click));
    }
    assert_eq!(app.chat_ui.blocked_details.get(&card), Some(&source));
    let CardKind::Chat(replacement) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("the replacement retains the pane's allocation");
    };
    replacement.id = TerminalId::new();
    assert!(app.blocked_details_text(card).is_none());
}

#[test]
fn a_startup_refusal_follows_the_peers_fresh_chat_on_either_side_of_projection() {
    for peer_first in [false, true] {
        let (mut app, card) = shared_blocked_app();
        let CardKind::Chat(source) = &app.card_state(card).unwrap().kind else {
            panic!("the shared pane holds a saved chat");
        };
        let source = source.clone();
        app.cards.insert(card, CardRuntime::Loading);
        app.chat_ui.blocked_starts.remove(&card);
        app.chat_ui.drafts.insert(card, "Saved unsent note.".into());
        drop(app.start_chat(card, source.clone(), chat::Intent::Restore, None, false));
        let target = chat_runtime_attempt(&app, card);

        let early = peer_first.then(|| publish_peer_fresh(&mut app, card));
        answer_start(
            &mut app,
            target,
            Err(chat::StartFailure {
                message: "The previous conversation could not reopen".into(),
                recovery: chat::Recovery::Blocked,
            }),
        );

        let canonical = early.unwrap_or_else(|| {
            assert!(matches!(
                app.cards.get(&card),
                Some(CardRuntime::Failed(terminal_failure::Failure::ChatStart {
                    source: refused,
                    ..
                })) if refused.as_ref() == &source
            ));
            publish_peer_fresh(&mut app, card)
        });
        assert_eq!(
            app.card_state(card).unwrap().kind,
            CardKind::Chat(canonical)
        );
        assert!(!app.chat_ui.blocked_starts.contains_key(&card));
        assert!(!matches!(
            app.cards.get(&card),
            Some(CardRuntime::Failed(_))
        ));
        assert_eq!(
            app.chat_composer_text(card).as_deref(),
            Some("Saved unsent note.")
        );
    }
}

#[test]
fn only_the_sending_conversation_can_match_a_reclaimed_close_send() {
    let prompt = "Keep this unsent note.";
    for peer_replaced in [false, true] {
        let (mut app, card) = shared_blocked_app();
        assert_eq!(chat_runtime(&app, card).composer.text(), prompt);
        let target = chat_runtime(&app, card).target;
        let theme = chat_runtime(&app, card).syntax_theme;
        Arc::make_mut(&mut app.durable).kept_chat_drafts.insert(
            card,
            crate::model::KeptChatDraft {
                text: prompt.into(),
                sending: true,
                sent_after: SentAfter::Different,
                closed_at_unix_ms: unix_millis(),
                ..Default::default()
            },
        );
        assert!(app.reclaim_kept_draft(card));

        if peer_replaced {
            let view = &mut app.workspace_model.views[0];
            let CardKind::Chat(canonical) = &mut view.panes[0].kind else {
                panic!("the shared pane holds a saved chat");
            };
            canonical.launch.session_id = Some("peer-conversation".into());
            view.revision += 1;
            drop(app.reconcile_shared_views());
        }
        let CardKind::Chat(session) = app.card_state(card).unwrap().kind.clone() else {
            panic!("the pane holds the conversation to attach");
        };
        let snapshot = Snapshot {
            generation: 1,
            ready: true,
            session_id: session.launch.session_id.clone(),
            items: vec![super::tests::item(
                "matching-prompt",
                chat::Role::User,
                super::tests::text(prompt),
            )],
            ..Snapshot::default()
        };
        let handle = Arc::new(ClientHandle::fixture(session.clone(), snapshot));
        let mut runtime = Runtime::new(target, session, Connection::Live(handle), true, theme);
        runtime.refresh();
        assert_eq!(
            user_messages(&runtime.snapshot).next_back().unwrap().1,
            prompt
        );
        app.restore_saved_draft(card, &mut runtime);

        assert_eq!(
            runtime.composer.text(),
            if peer_replaced { prompt } else { "" }
        );
        assert!(!app.chat_ui.sending_on_close.contains_key(&card));
    }
}

#[test]
fn a_superseded_start_cannot_reinstate_an_update_hold() {
    let (mut app, card) = shared_blocked_app();
    let CardKind::Chat(source) = app.card_state(card).unwrap().kind.clone() else {
        panic!("the shared pane holds a saved chat");
    };
    app.cards.insert(card, CardRuntime::Loading);
    app.chat_ui.blocked_starts.remove(&card);
    app.chat_ui
        .drafts
        .insert(card, "Keep this while reopening.".into());
    drop(app.start_chat(card, source, chat::Intent::Restore, None, false));
    let target = chat_runtime_attempt(&app, card);
    let canonical = publish_peer_fresh(&mut app, card);

    answer_start(
        &mut app,
        target,
        Err(chat::StartFailure {
            message: "The background service was restoring chats".into(),
            recovery: chat::Recovery::UpdateRecovery,
        }),
    );

    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(canonical)
    );
    assert_eq!(app.chat_ui.update_recovery.wait, UpdateWait::Unconfirmed);
    assert!(!app.chat_ui.blocked_starts.contains_key(&card));
    assert_eq!(
        app.chat_composer_text(card).as_deref(),
        Some("Keep this while reopening.")
    );
}

#[test]
fn a_new_named_chat_does_not_attribute_the_change_to_another_window() {
    let (mut app, card) = shared_blocked_app();
    let mut view = app.workspace_model.views[0].clone();
    let CardKind::Chat(canonical) = &mut view.panes[0].kind else {
        panic!("the shared pane holds a chat");
    };
    canonical.launch.session_id = Some("new-provider-conversation".into());
    view.revision += 1;
    app.workspace_model.views = vec![view];
    drop(app.reconcile_shared_views());

    let notice = &app.status.as_ref().unwrap().message;
    assert!(notice.starts_with(blocked_recovery::REPLACED_CONVERSATION));
    assert!(notice.ends_with(blocked_recovery::REPLACED_KEEPS_MESSAGE));
    assert!(app.card_state(card).is_some_and(|state| {
        matches!(&state.kind, CardKind::Chat(chat)
                if chat.launch.session_id.as_deref() == Some("new-provider-conversation"))
    }));
}

#[test]
fn a_superseded_start_carries_update_held_work_without_sending_it_or_restoring_the_old_account() {
    let (mut app, card) = shared_blocked_app();
    let CardKind::Chat(source) = &app.card_state(card).unwrap().kind else {
        panic!("the shared pane holds a saved chat");
    };
    let source = source.clone();
    app.cards.insert(card, CardRuntime::Loading);
    app.chat_ui.blocked_starts.remove(&card);
    app.chat_ui.drafts.insert(card, "Newer draft".into());
    let attachment = Attachment {
        path: PathBuf::from("/checkout/note.txt"),
        reference: None,
    };
    app.chat_ui.held_for_update.insert(
        card,
        vec![crate::model::UpdateHeldPrompt {
            text: "Old update-held prompt".into(),
            attachments: vec![attachment.clone()],
            ..Default::default()
        }],
    );
    let request = uuid::Uuid::new_v4();
    app.chat_ui.restorable_accounts.insert(
        card,
        RestorableAccount {
            provider: source.launch.provider,
            key: uuid::Uuid::new_v4(),
            request: Some(request),
            failure: None,
            resend: None,
        },
    );
    drop(app.start_chat(card, source, chat::Intent::Restore, None, false));
    let attempt = chat_runtime_attempt(&app, card);
    let mut view = app.workspace_model.views[0].clone();
    let CardKind::Chat(canonical) = &mut view.panes[0].kind else {
        panic!("the shared pane holds a chat");
    };
    canonical.launch.session_id = Some("new-provider-conversation".into());
    view.revision += 1;
    app.workspace_model.views = vec![view];
    drop(app.reconcile_shared_views());
    let failure = chat::StartFailure {
        message: "The old account could not reopen".into(),
        recovery: chat::Recovery::Account(None),
    };
    let reply = Ready(Arc::new(Mutex::new(Some(Err(failure)))));
    drop(app.handle_chat_ui(Action::Ready(attempt, reply)));
    let replacement_notice = app.status.as_ref().unwrap().message.clone();
    drop(app.handle_chat_ui(Action::AccountRestored(
        card,
        request,
        Err("Old restore failed".into()),
    )));

    assert_eq!(app.status.as_ref().unwrap().message, replacement_notice);
    assert!(!app.chat_ui.restorable_accounts.contains_key(&card));
    assert!(!app.chat_ui.removed_accounts.contains(&card));
    let saved = app.persistent_workspace();
    assert_eq!(
        saved.chat_drafts[&card],
        "Old update-held prompt\nNewer draft"
    );
    assert_eq!(saved.chat_draft_attachments[&card], [attachment]);
    assert!(!saved.chat_update_held.contains_key(&card));
    assert!(!app.chat_ui.held_for_update.contains_key(&card));
}

#[test]
fn a_previous_runtime_cannot_name_a_peers_fresh_conversation() {
    use crate::model::ChannelTitleSource;
    use crate::workspace_model::ModelEdit;

    let (mut app, card) = shared_blocked_app();
    let previous = app.workspace_model.views[0].clone();
    let CardKind::Chat(source) = &previous.panes[0].kind else {
        panic!("the shared pane holds a chat");
    };
    let fresh = source.fresh_start().unwrap();
    let target = chat_runtime(&app, card).target;
    let (publisher, requests) = crate::app::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
    channel.title.clear();
    channel.title_source = ChannelTitleSource::Prompt;
    app.workspace_model.views[0].revision += 1;
    app.workspace_model.views[0].panes[0].kind = CardKind::Chat(fresh);

    app.publish_observed_channel_name(
        target,
        "Previous title".into(),
        ChannelTitleSource::Provider,
    );
    assert!(requests.try_recv().is_err());
    assert!(app.durable.channels[0].title.is_empty());

    // Clearing the name of the current conversation can still suggest it.
    app.workspace_model.views = vec![previous];
    app.publish_observed_channel_name(
        target,
        "Previous title".into(),
        ChannelTitleSource::Provider,
    );
    assert!(matches!(requests.try_recv().unwrap(),
        ModelEdit::SuggestConversationTitle { title, .. } if title == "Previous title"));
}

#[test]
fn a_peer_fresh_edit_replaces_only_an_automatic_pane_title() {
    use crate::workspace_model::{ModelEdit, views::Change};

    for manual in [false, true] {
        let (mut app, card) = shared_blocked_app();
        let canonical = &mut app.workspace_model.views[0].panes[0];
        canonical.title = "Title from the previous conversation".into();
        canonical.user_title = manual.then(|| "Title chosen by the user".into());
        let CardKind::Chat(source) = &canonical.kind else {
            panic!("the shared pane holds a chat");
        };
        let source = source.clone();
        let draft = source.fresh_start().unwrap();
        let automatic = draft.launch.provider.chat_title();
        let (publisher, requests) = crate::app::workspace_model_sync::test_model_channel();
        app.workspace_model_tx = publisher;
        assert!(app.queue_shared_fresh_chat(card, &source, draft).is_some());
        let edit = requests.try_recv().unwrap();
        let ModelEdit::ChangeView {
            change: Change::Update { pane, .. },
            ..
        } = edit
        else {
            panic!("expected a shared pane update");
        };
        assert_eq!(
            pane.title,
            if manual {
                "Title chosen by the user"
            } else {
                automatic
            }
        );
    }
}

#[test]
fn a_stopped_pane_with_nothing_unsent_only_explains_the_new_conversation() {
    let (mut app, card) = shared_blocked_app();
    let target = chat_runtime(&app, card).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::new());
    publish_peer_fresh(&mut app, card);
    assert!(!app.chat_ui.drafts.contains_key(&card));
    assert_eq!(
        app.status.as_ref().unwrap().message,
        blocked_recovery::REPLACED_ELSEWHERE
    );
}

#[test]
fn a_live_or_starting_pane_is_not_taken_down_for_a_peer_fresh() {
    // A conversation still running here is not a stopped one to let go of.
    let (mut app, card) = shared_blocked_app();
    let target = chat_runtime(&app, card).target;
    let view = app.chat_runtime_mut(target).unwrap();
    view.start_blocked = None;
    view.error = None;
    view.set_disconnected(false);
    Arc::make_mut(&mut view.snapshot).exited = false;
    publish_peer_fresh(&mut app, card);
    assert_eq!(chat_runtime(&app, card).target, target);

    // A start of this window's own settles before the pane follows.
    let (mut app, card) = shared_blocked_app();
    let target = chat_runtime(&app, card).target;
    let draft = match &app.card_state(card).unwrap().kind {
        CardKind::Chat(session) => session.clone(),
        _ => unreachable!(),
    };
    app.chat_ui.fresh_starts.insert(
        card,
        blocked_recovery::PendingFreshStart::for_test(app.workspace_model.identity, draft),
    );
    let CardKind::Chat(source) = app.workspace_model.views[0].panes[0].kind.clone() else {
        unreachable!()
    };
    assert!(!app.chat_shows_replaced_conversation(card, &source.fresh_start().unwrap()));
    app.chat_ui.fresh_starts.remove(&card);
    assert!(app.chat_shows_replaced_conversation(card, &source.fresh_start().unwrap()));
    assert_eq!(chat_runtime(&app, card).target, target);
}

#[test]
fn shared_fresh_waits_for_the_daemon_to_publish_its_exact_draft() {
    use crate::app::workspace_model_sync::ModelUpdate;
    use crate::workspace_model::delta::{EditReceipt, ViewChanges};

    let (mut app, card, requests) = shared_fresh_app(true);
    let edit = requests.unwrap().try_recv().unwrap();
    let pending = &app.chat_ui.fresh_starts[&card];
    let fresh = pending.draft.clone();
    assert!(fresh.is_unstarted());
    assert!(app.chat_ui.attempt(card).is_none());
    assert_eq!(pending.registry, app.workspace_model.identity);
    assert!(!app.chat_offers_fresh_conversation(card));
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );

    drop(app.reconcile_shared_views());
    assert_eq!(
        app.card_state(card).unwrap().kind,
        app.workspace_model.views[0].panes[0].kind
    );

    let mut published = app.workspace_model.views[0].clone();
    published.revision += 1;
    published.panes[0].kind = CardKind::Chat(fresh.clone());
    drop(app.apply_workspace_model_update(ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: app.workspace_model.identity,
            sequence: 1,
            effects: Default::default(),
        },
        edit,
        views: ViewChanges {
            sequence: 1,
            views: vec![published],
            ..Default::default()
        },
    }));
    let attempt = app.chat_ui.attempt(card).unwrap();
    assert_eq!(attempt.intent, chat::Intent::Start);
    assert_eq!(attempt.session, fresh);
    let target = attempt.target;
    assert!(!app.chat_ui.fresh_starts.contains_key(&card));
    drop(app.settle_fresh_chat_starts());
    assert_eq!(chat_runtime_attempt(&app, card), target);
}

#[test]
fn a_shared_fresh_with_no_publisher_keeps_the_stopped_pane_retryable() {
    let (mut app, card, _requests) = shared_fresh_app(false);
    assert!(app.chat_ui.attempt(card).is_none());
    assert!(!app.chat_ui.fresh_starts.contains_key(&card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        app.workspace_model.views[0].panes[0].kind
    );
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );
    assert!(app.chat_offers_fresh_conversation(card));
    let (publisher, _requests) = crate::app::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = publisher;
    drop(app.handle_chat_ui(Action::StartFresh(card)));
    let closing = fresh_close_request(&app, card);
    drop(app.handle_chat_ui(fresh_close_answer(closing, Ok(()))));
    assert!(app.chat_ui.fresh_starts.contains_key(&card));
}

#[test]
fn a_refused_shared_fresh_reports_the_reason_and_keeps_the_composer_text() {
    use crate::app::workspace_model_sync::ModelUpdate;
    use crate::workspace_model::{ModelEdit, views::Change};

    let busy = crate::workspace_model::views::PANE_EDIT_BUSY;
    for (refusal, said) in [
        (busy, busy),
        (
            "the shared workspace model store is unavailable",
            "A new chat couldn't be started here. Try again.",
        ),
    ] {
        let (mut app, card, requests) = shared_fresh_app(true);
        let requests = requests.unwrap();
        let (scope, operation) = std::iter::from_fn(|| requests.try_recv().ok())
            .find_map(|edit| match edit {
                ModelEdit::ChangeView {
                    scope,
                    operation,
                    change: Change::Update { pane, .. },
                    ..
                } if pane.id == card => Some((scope, operation)),
                _ => None,
            })
            .expect("Fresh publishes a source edit before starting");
        drop(app.apply_workspace_model_update(ModelUpdate::ViewRefused {
            scope,
            operation,
            error: refusal.into(),
        }));
        // It is said where Start a new conversation was pressed.
        assert_eq!(chat_runtime(&app, card).composer_note(), Some(said));
        assert!(app.status.is_none());
        assert!(!app.chat_ui.fresh_starts.contains_key(&card));
        assert!(app.chat_ui.attempt(card).is_none());
        assert!(app.chat_offers_fresh_conversation(card));
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note."
        );
    }
}

#[test]
fn a_registry_change_releases_a_pending_fresh_without_starting_it() {
    use crate::app::workspace_model_sync::ModelUpdate;

    let (mut app, card, _requests) = shared_fresh_app(true);
    let mut model = (*app.workspace_model).clone();
    model.identity = uuid::Uuid::new_v4();
    drop(
        app.apply_workspace_model_update(ModelUpdate::ConnectedClosed {
            model,
            closed: Vec::new(),
            proof: None,
        }),
    );
    assert!(!app.chat_ui.fresh_starts.contains_key(&card));
    assert!(app.chat_ui.attempt(card).is_none());
    assert!(app.chat_offers_fresh_conversation(card));
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );
}

#[test]
fn a_fresh_close_receipt_keeps_the_reader_until_writable_and_replays_once() {
    for runtime in [false, true] {
        let (mut app, card) = blocked_app(true, true, runtime);
        drop(app.handle_chat_ui(Action::StartFresh(card)));
        let closing = fresh_close_request(&app, card);
        let original = closing.2.clone();
        let Phase::Closing {
            restart: Some(replacement),
            ..
        } = &app.chat_ui.phases[&card]
        else {
            panic!("Fresh must have a replacement staged behind its close");
        };
        let replacement = replacement.clone();
        app.set_workspace_reopening(Some(
            crate::app::shared_views::WorkspaceReopening::Unverified,
        ));
        for _ in 0..2 {
            drop(app.handle_chat_ui(fresh_close_answer(closing.clone(), Ok(()))));
            assert_eq!(fresh_close_request(&app, card), closing);
        }
        assert!(app.chat_ui.attempt(card).is_none());
        assert_eq!(app.card_state(card).unwrap().kind, CardKind::Chat(original));
        if runtime {
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "Keep this unsent note."
            );
        } else {
            assert!(matches!(&app.cards[&card], CardRuntime::Failed(_)));
            assert_eq!(app.chat_ui.drafts[&card], "Keep this unsent note.");
        }

        app.set_workspace_reopening(None);
        drop(app.resume_workspace_chat_transitions());
        answer_local_fresh_record(&mut app, card);
        let attempt = chat_runtime_attempt(&app, card);
        let Some(CardKind::Chat(shown)) = app.card_state(card).map(|state| state.kind.clone())
        else {
            panic!("the recorded draft is shown");
        };
        assert_eq!(
            shown,
            chat::Session {
                id: shown.id,
                ..replacement
            }
        );
        assert_eq!(app.chat_ui.drafts[&card], "Keep this unsent note.");
        drop(app.resume_workspace_chat_transitions());
        drop(app.handle_chat_ui(fresh_close_answer(closing, Ok(()))));
        assert_eq!(chat_runtime_attempt(&app, card), attempt);
    }
}

#[test]
fn a_held_fresh_close_rechecks_the_saved_descriptor_on_writable_resume() {
    let (mut app, card) = blocked_app(true, true, true);
    drop(app.handle_chat_ui(Action::StartFresh(card)));
    let closing = fresh_close_request(&app, card);
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    drop(app.handle_chat_ui(fresh_close_answer(closing.clone(), Ok(()))));
    assert_eq!(fresh_close_request(&app, card), closing);

    let mut replacement = closing.2;
    replacement
        .launch
        .recipe
        .environment
        .insert("CHANGED".into(), "1".into());
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(replacement.clone());
    app.set_workspace_reopening(None);
    drop(app.resume_workspace_chat_transitions());

    assert!(!app.chat_start_pending(card));
    assert_eq!(
        app.card_state(card).unwrap().kind,
        CardKind::Chat(replacement)
    );
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );
}

#[test]
fn a_refused_fresh_close_settles_without_waiting_for_the_writer() {
    let (mut app, card) = blocked_app(true, true, true);
    drop(app.handle_chat_ui(Action::StartFresh(card)));
    let closing = fresh_close_request(&app, card);
    let original = closing.2.clone();
    app.set_workspace_reopening(Some(
        crate::app::shared_views::WorkspaceReopening::Unverified,
    ));
    drop(app.handle_chat_ui(fresh_close_answer(
        closing,
        Err("checked retirement refused".into()),
    )));
    assert!(!app.chat_start_pending(card));
    assert_eq!(app.chat_return_session(card), Some(original.clone()));
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );

    drop(app.handle_chat_ui(Action::StartFresh(card)));
    assert!(!app.chat_start_pending(card));
    app.set_workspace_reopening(None);
    drop(app.resume_workspace_chat_transitions());
    assert!(app.chat_ui.attempt(card).is_none());
    assert_eq!(app.chat_return_session(card), Some(original));
}

#[test]
fn blocked_runtime_primary_hides_temporal_and_internal_reasons() {
    for raw in [
        "Daemon proof changed",
        "The saved conversation could not be reopened yet, so nothing was restarted or resent. Retained actor requires completed retirement",
    ] {
        let (mut app, card) = blocked_app(true, true, true);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.error = Some(raw.into());
        runtime.refresh_failure_ui();
        let incident = runtime.failure_ui.incidents.last().unwrap();
        let (tree, _) = frame(runtime.failure_view(incident), 900.0, None);
        assert!(labels(&tree).contains(&blocked_recovery::HEADLINE));
        assert!(!labels(&tree).contains(&raw));
        assert!(!runtime.stopped(false, false).guidance.contains("actor"));
        assert!(!runtime.stopped(false, false).guidance.contains("yet"));
        let key = incident.key.clone();
        drop(app.handle_chat_ui(Action::ToggleFailure(target, key.clone())));
        let runtime = chat_runtime(&app, card);
        let incident = runtime
            .failure_ui
            .incidents
            .iter()
            .find(|incident| incident.key == key)
            .unwrap();
        let (tree, _) = frame(runtime.failure_view(incident), 900.0, None);
        // The opened Details hold the report as text; its button names only the
        // plain summary.
        assert!(
            a11y_nodes(&tree)
                .filter_map(|node| node.node().value())
                .any(|text| text.contains(raw))
        );
        assert!(
            runtime
                .failure_details(&incident.key)
                .unwrap()
                .contains(raw)
        );
    }
}

#[test]
fn blocked_saved_history_loading_keeps_enabled_close() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::live_chat_for_provider(&mut app, Provider::Claude, Some(KNOWN_THREAD));
    let target = chat_runtime(&app, card).target;
    let mut source = chat_runtime(&app, card).session.clone();
    source.native_continuity = chat::NativeContinuity::ReconnectOnly;
    source.terminal = None;
    source.owned_codex_listener = None;
    assert!(source.is_saved_claude_history());
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.session = source.clone();
    runtime.start_blocked = Some(blocked_recovery::Reopen::Unproven);
    let snapshot = Arc::make_mut(&mut runtime.snapshot);
    snapshot.exited = true;
    snapshot.history_loading = true;
    snapshot.read_only_reason = Some("Saved history is read-only".into());
    snapshot.native_continuity = source.native_continuity.clone();
    snapshot.error = None;
    snapshot.busy = false;
    snapshot.waiting = false;
    snapshot.requests.clear();
    // A saved-history reader attaches the named source. The live-start helper
    // above attached before learning the thread ID from its first snapshot.
    runtime.connection = Connection::Live(Arc::new(ClientHandle::fixture(
        source,
        runtime.snapshot.as_ref().clone(),
    )));
    assert!(runtime.has_connected_saved_history(&runtime.snapshot));
    let (_, messages) = frame(app.card_view(card, true, false), 900.0, Some("Close"));
    assert!(matches!(messages.as_slice(), [Message::CloseCard(id)] if *id == card));
}

#[test]
fn blocked_first_message_explains_unchanged_send_and_close_requires_discard() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    tests::write(&mut app, card, "Keep this unsent note.");
    tests::submit(&mut app, card);
    let attempt = tests::chat_runtime_attempt(&app, card);
    tests::answer_start(
        &mut app,
        attempt,
        Err(chat::StartFailure {
            message: "Codex RPC error: Not logged in".into(),
            recovery: chat::Recovery::Blocked,
        }),
    );
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.refresh_failure_ui();
    assert!(
        runtime.composer_available(false),
        "editing and copying stay available"
    );
    assert!(
        runtime.auth_error().is_none(),
        "raw text cannot authorize an unknown remedy"
    );
    let (tree, mut close) = frame(app.card_view(card, true, false), 900.0, Some("Close"));
    assert!(labels(&tree).contains(&blocked_recovery::DRAFT_HEADLINE));
    assert!(labels(&tree).contains(&blocked_recovery::DRAFT_GUIDANCE));
    let send = a11y_nodes(&tree)
        .filter(|node| {
            node.node().role() == Role::Button
                && node
                    .node()
                    .label()
                    .is_some_and(|text| text.starts_with("Send message"))
        })
        .collect::<Vec<_>>();
    assert_eq!(send.len(), 1);
    assert!(
        !send[0].node().is_disabled(),
        "pressing Send says why it can't send"
    );
    // Exercise the mounted editor's actual Enter binding as well as the
    // Submit guard below. Editing remains independently usable.
    {
        use iced::{
            advanced::{Layout, Shell, clipboard, layout, widget::Tree},
            keyboard,
        };
        let renderer = crate::app::tests::headless_renderer();
        let mut element = app.card_view(card, true, false);
        let mut tree = Tree::new(&element);
        let viewport = iced::Rectangle::with_size(iced::Size::new(900.0, 800.0));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, viewport.size()),
        );
        operated(
            &mut element,
            &mut tree,
            &node,
            &renderer,
            iced::advanced::widget::operation::focusable::focus::<()>(card_control_id(
                card,
                "chat-composer",
            )),
        );
        let event = iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            iced::mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(
            messages.iter().any(|message| matches!(message,
                Message::ChatUi(Action::Submit(actual, _)) if *actual == target)),
            "Enter asks to send, which the composer refuses with a reason"
        );
        assert!(messages.iter().all(|message| !matches!(
            message,
            Message::ChatUi(Action::Composer(
                _,
                text_editor::Action::Edit(text_editor::Edit::Enter)
            ))
        )));
    }
    drop(app.handle_chat_ui(Action::Composer(
        target,
        text_editor::Action::Move(text_editor::Motion::DocumentStart),
    )));
    drop(app.handle_chat_ui(Action::Composer(
        target,
        text_editor::Action::Select(text_editor::Motion::DocumentEnd),
    )));
    assert_eq!(
        chat_runtime(&app, card).composer.selection().as_deref(),
        Some("Keep this unsent note.")
    );

    drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
    assert!(
        app.chat_ui.attempt(card).is_none(),
        "an unchanged Send cannot restart"
    );
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );
    assert!(
        chat_runtime(&app, card)
            .composer_note()
            .is_some_and(|note| note.ends_with("Your message is kept.")),
        "the composer says why it sent nothing: {:?}",
        chat_runtime(&app, card).composer_note()
    );
    drop(app.update(close.pop().unwrap()));
    assert!(app.chat_close_dialog_visible());
    let (tree, mut cancel) = frame(app.chat_close_dialog(), 900.0, Some("Cancel"));
    assert!(labels(&tree).contains(&"Discard this message?"));
    assert!(labels(&tree).contains(&"Closing this tab discards your unsent message."));
    drop(app.update(cancel.pop().unwrap()));
    assert!(!app.chat_close_dialog_visible());
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );
    assert!(app.card_state(card).unwrap().existence.is_open());
    drop(app.update(Message::CloseCard(card)));
    let (_, mut discard) = frame(app.chat_close_dialog(), 900.0, Some("Discard"));
    drop(app.update(discard.pop().unwrap()));
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

#[test]
fn typed_remediable_first_message_keeps_send_enabled() {
    for recovery in [chat::Recovery::Account(None), chat::Recovery::Retry] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        app.workspace.resize_viewport(1200.0);
        let card = tests::draft_chat(&mut app);
        tests::write(&mut app, card, "Keep this unsent note.");
        tests::submit(&mut app, card);
        let attempt = tests::chat_runtime_attempt(&app, card);
        tests::answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure {
                message: "fixture typed remediable refusal".into(),
                recovery,
            }),
        );
        assert!(chat_runtime(&app, card).start_blocked.is_none());
        let (tree, _) = frame(app.card_view(card, true, false), 900.0, None);
        assert!(a11y_nodes(&tree).any(|node| {
            node.node().role() == Role::Button
                && node
                    .node()
                    .label()
                    .is_some_and(|text| text.starts_with("Send message"))
                && !node.node().is_disabled()
                && !node.node().is_hidden()
        }));
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note."
        );
    }
}

#[test]
fn choosing_another_model_lifts_a_blocked_first_start() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    let provider = chat_runtime(&app, card).session.launch.provider;
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.start_blocked = Some(blocked_recovery::Reopen::Unproven);
    runtime.error = Some("permanent launch refusal".into());
    runtime.replace_draft(text_editor::Content::with_text("Keep this unsent note."));
    assert!(app.chat_retry_blocked(card));
    let current = chat_runtime(&app, card).snapshot.selected_model.clone();
    drop(app.handle_chat_ui(Action::DraftModel(target, provider, current)));
    assert!(
        app.chat_retry_blocked(card),
        "re-picking the current model names the same refused launch"
    );
    assert_eq!(
        chat_runtime(&app, card).error.as_deref(),
        Some("permanent launch refusal")
    );
    drop(app.handle_chat_ui(Action::DraftModel(
        target,
        provider,
        Some("another-model".into()),
    )));
    let runtime = chat_runtime(&app, card);
    assert!(
        !app.chat_retry_blocked(card),
        "the refusal answered the previous launch, not the one now chosen"
    );
    assert!(
        runtime.error.is_none(),
        "the old diagnostic no longer applies"
    );
    assert_eq!(runtime.composer.text().trim_end(), "Keep this unsent note.");
}

#[test]
fn blocked_attachment_only_draft_close_requires_discard_and_cancel_keeps_it() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.start_blocked = Some(blocked_recovery::Reopen::Unproven);
    runtime
        .attachments
        .push(Attachment::file("/project/unsent.txt"));
    drop(app.update(Message::CloseCard(card)));
    assert!(app.chat_close_dialog_visible());
    let (_, mut cancel) = frame(app.chat_close_dialog(), 900.0, Some("Cancel"));
    drop(app.update(cancel.pop().unwrap()));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        chat_runtime(&app, card).attachments,
        [Attachment::file("/project/unsent.txt")]
    );
    assert!(chat_runtime(&app, card).composer_available(false));
}

#[test]
fn blocked_saved_source_cannot_retry_through_auth_text_or_stale_account_recovery() {
    for snapshot_auth in [false, true] {
        let (mut app, card) = blocked_app(true, true, true);
        let target = chat_runtime(&app, card).target;
        let raw = "Codex RPC error: Not logged in";
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.start_blocked = None;
        runtime.disconnected = true;
        if snapshot_auth {
            Arc::make_mut(&mut runtime.snapshot).error = Some(raw.into());
            runtime.error = Some("permanent launch refusal".into());
        } else {
            runtime.error = Some(raw.into());
        }
        assert_eq!(
            runtime.auth_error(),
            Some(raw),
            "prove the heuristic would recognize these bytes"
        );
        assert!(
            app.chat_auth_resume_enabled(target),
            "the same raw bytes on an ordinary remediable source have a valid account recovery path"
        );
        let (tree, messages) = frame(
            app.card_view(card, true, false),
            1200.0,
            Some("Resume chat"),
        );
        assert!(
            matches!(messages.as_slice(), [Message::ChatUi(Action::ResumeAfterSignIn(actual))] if *actual == target)
        );
        assert!(
            a11y_nodes(&tree).any(|node| {
                node.node().role() == Role::Button
                    && node.node().label() == Some("Sign in")
                    && !node.node().is_disabled()
                    && !node.node().is_hidden()
            }),
            "known remediable sign-in remains accessible"
        );
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.start_blocked = Some(blocked_recovery::Reopen::Unproven);
        let source = runtime.return_session();
        // Exercise the replay handler before display assertions: the negative
        // control must reach the actual forbidden retry, not stop at a label.
        drop(app.handle_chat_ui(Action::ResumeAfterSignIn(target)));
        assert!(
            app.chat_ui.attempt(card).is_none(),
            "permanent refusal cannot generate a new attempt through auth recovery"
        );
        assert!(
            app.chat_retry_blocked(card),
            "auth text cannot reset the permanent refusal"
        );
        assert!(chat_runtime(&app, card).auth_error().is_none());
        assert!(!app.chat_auth_recovery_enabled(target));
        assert!(!app.chat_auth_resume_enabled(target));
        assert!(app.chat_auth_recovery(chat_runtime(&app, card)).is_none());
        drop(app.handle_chat_ui(Action::SignIn(target, Account::system(Provider::Codex))));
        assert!(!app.account_sign_in_running(&Account::system(Provider::Codex)));
        let (tree, _) = frame(app.card_view(card, true, false), 1200.0, Some("Close"));
        assert!(
            labels(&tree)
                .iter()
                .all(|text| !text.starts_with("Sign in") && *text != "Resume chat")
        );
        assert!(app.chat_offers_fresh_conversation(card));
        drop(app.handle_chat_ui(Action::Reconnect(target)));
        drop(app.handle_chat_ui(Action::ResumeSaved(target)));
        assert!(app.chat_retry_blocked(card));
        assert!(app.chat_ui.attempt(card).is_none());

        // These entries belonged to a previous typed Account failure. They
        // cannot authorize an action after a permanent refusal supersedes it.
        let other = app.account_ui.add_managed_fixture(Provider::Codex, 7844);
        let directory = tempfile::tempdir().unwrap();
        let homes = crate::account::home::Homes::at(directory.path().join("accounts"));
        let (key, home) = homes.create(Provider::Codex, None).unwrap();
        app.account_ui.use_homes(homes.clone());
        app.chat_ui.removed_accounts.insert(card);
        app.chat_ui.restorable_accounts.insert(
            card,
            RestorableAccount {
                provider: Provider::Codex,
                key,
                request: None,
                failure: None,
                resend: None,
            },
        );
        assert!(app.account_recovery_controls(card).is_none());
        drop(app.handle_chat_ui(Action::RecoverAccount(card, other)));
        drop(app.handle_chat_ui(Action::RestoreAccount(card)));
        assert!(app.chat_ui.restorable_accounts[&card].request.is_none());
        assert!(app.chat_ui.attempt(card).is_none());
        let request = uuid::Uuid::new_v4();
        app.chat_ui
            .restorable_accounts
            .get_mut(&card)
            .unwrap()
            .request = Some(request);
        let reason = chat_runtime(&app, card).error.clone();
        drop(app.handle_chat_ui(Action::AccountRestored(
            card,
            request,
            Err("stale account failure".into()),
        )));
        assert_eq!(chat_runtime(&app, card).error, reason);
        let mut registry = crate::account::registry::Registry::default();
        assert!(
            registry
                .restore(
                    crate::account::registry::Registered {
                        key,
                        provider: Provider::Codex,
                        linked_home: None,
                        label: None,
                        email: Some("fixture@example.invalid".into()),
                        organization: None,
                        added_at: 1,
                    },
                    &[],
                    &homes
                )
                .is_none()
        );
        let request = uuid::Uuid::new_v4();
        app.chat_ui
            .restorable_accounts
            .get_mut(&card)
            .unwrap()
            .request = Some(request);
        drop(app.handle_chat_ui(Action::AccountRestored(
            card,
            request,
            Ok(Box::new(crate::account::remote::RestoredHome {
                registry,
                restored: crate::account::registry::Restored::Listed,
            })),
        )));
        let restored = Account::managed(Provider::Codex, key, home).id();
        assert!(
            app.known_account(&restored).is_none(),
            "a blocked card does not install a reply's registry snapshot"
        );
        assert!(app.chat_retry_blocked(card));
        assert!(app.chat_ui.attempt(card).is_none());
        assert_eq!(app.chat_return_session(card), Some(source));
        assert_eq!(chat_runtime(&app, card).error, reason);
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note."
        );
    }
}

/// Restarting the window's own computer brings back no chat of another one,
/// so the headline and the caption name the one the chat ran on.
#[test]
fn a_chat_that_waits_for_a_restart_names_the_computer_it_ran_on() {
    use blocked_recovery::{Reopen, unproven_headline};
    assert_eq!(
        Reopen::AfterRestart.reopen_label(),
        "Try again after restart"
    );
    assert_eq!(Reopen::RecheckOwner.reopen_label(), "Try again");
    for runtime in [false, true] {
        let (mut app, card) = blocked_app_with(true, false, runtime, Reopen::AfterRestart);
        let computer = if runtime {
            chat_runtime_mut(&mut app, card).files_elsewhere = Some("studio".into());
            "studio"
        } else {
            // One this window has no name for.
            let id = "5d0c2a9e-2f4b-4b8e-9a43-0f6f1f3e8b17".parse().unwrap();
            crate::app::device_keys::place_card_on(
                &mut app,
                card,
                crate::device::DeviceKey::Device(id),
            );
            "another computer"
        };
        let (tree, _) = frame(app.card_view(card, true, false), 900.0, None);
        let mut said: Vec<String> = labels(&tree).into_iter().map(str::to_owned).collect();
        if !runtime {
            // Until this window has read what is shared, the pane says that
            // it waits for that instead.
            said.extend(app.blocked_failure_guidance(card));
        }
        let headline = unproven_headline(Provider::Codex, false);
        assert!(said.contains(&headline), "{said:?}");
        let guidance = format!("Restart {computer} to continue this chat.");
        assert!(said.contains(&guidance), "{said:?}");
        assert!(
            said.iter().all(|label| !label.contains("this computer")),
            "{said:?}"
        );
    }

    // On this computer, restarting ends the window, so retrying after restart
    // is neither offered as a button nor allowed as a send loop; on another
    // computer, both stay available.
    let (local_failed, card) = blocked_app_with(true, true, false, Reopen::AfterRestart);
    let local_buttons = buttons(&local_failed, card);
    assert!(
        local_buttons
            .iter()
            .all(|(label, _)| label != "Try again after restart"),
        "{local_buttons:?}"
    );
    assert!(
        local_buttons.contains(&("Start a new chat".to_owned(), true)),
        "{local_buttons:?}"
    );
    assert!(!local_failed.chat_takes_resume(card));

    let (mut remote_failed, card) = blocked_app_with(true, true, false, Reopen::AfterRestart);
    let id = "5d0c2a9e-2f4b-4b8e-9a43-0f6f1f3e8b17".parse().unwrap();
    crate::app::device_keys::place_card_on(
        &mut remote_failed,
        card,
        crate::device::DeviceKey::Device(id),
    );
    let remote_buttons = buttons(&remote_failed, card);
    assert!(
        remote_buttons.contains(&("Try again after restart".to_owned(), true)),
        "{remote_buttons:?}"
    );
    assert!(remote_failed.chat_takes_resume(card));

    let (local_rt, card) = blocked_app_with(true, true, true, Reopen::AfterRestart);
    let rt = chat_runtime(&local_rt, card);
    assert!(rt.send_refusal(true).is_some());
    assert!(rt.blocked_until(true).is_some());

    let (mut remote_rt, card) = blocked_app_with(true, true, true, Reopen::AfterRestart);
    chat_runtime_mut(&mut remote_rt, card).files_elsewhere = Some("studio".into());
    let rt = chat_runtime(&remote_rt, card);
    assert!(rt.send_refusal(true).is_none());
    assert!(rt.blocked_until(true).is_none());
}

/// Each permanent refusal's visible headline and caption say what the reason
/// does, and none promises Resume conversation from the new tab (+) menu: it
/// prepares or starts the same saved conversation and meets the same refusal.
#[test]
fn each_blocked_refusal_kind_renders_its_own_headline_and_caption() {
    use blocked_recovery::{
        CLOSE_GUIDANCE, FRESH_EXPLANATION, HEADLINE, Reopen, unproven_guidance, unproven_headline,
    };
    let here = "this computer";
    let provider = Provider::Codex;
    let restart = unproven_headline(provider, false);
    let fresh_restart = "Restart this computer to continue this chat, or start a new chat, which won't know this conversation.";
    let close_restart = "Restart this computer to continue this chat.";
    for (recovery, reopen, headline, fresh, close_only) in [
        (
            chat::Recovery::Blocked,
            Reopen::Unproven,
            HEADLINE,
            FRESH_EXPLANATION,
            CLOSE_GUIDANCE,
        ),
        (
            chat::Recovery::AfterRestart,
            Reopen::AfterRestart,
            restart.as_str(),
            fresh_restart,
            close_restart,
        ),
        (
            chat::Recovery::RecheckOwner,
            Reopen::RecheckOwner,
            restart.as_str(),
            "Try again once it has ended, or start a new chat, which won't know this conversation.",
            "Try again once it has ended.",
        ),
    ] {
        assert_eq!(Reopen::of(recovery), Some(reopen));
        assert_eq!(reopen.headline(provider), headline);
        assert!(!reopen.waits(), "its first button is the next step");
        for (valid_recipe, caption) in [(true, fresh), (false, close_only)] {
            for runtime in [false, true] {
                for (width, inspector) in [(900.0, false), (1280.0, false), (1280.0, true)] {
                    let (mut app, card) = blocked_app_with(true, valid_recipe, runtime, reopen);
                    app.workspace.resize_viewport(width);
                    assert!(app.chat_retry_blocked(card));
                    assert_eq!(app.chat_offers_fresh_conversation(card), valid_recipe);
                    let (tree, _) = if inspector {
                        drop(app.set_pane_inspector_open(card, true));
                        assert!(app.pane_inspectors.is_visible(card));
                        frame(cosmic::Application::view(&app), width, None)
                    } else {
                        frame(app.card_view(card, true, false), width, None)
                    };
                    if runtime {
                        assert_eq!(
                            chat_runtime(&app, card).emphasizes_recovery(),
                            !reopen.waits()
                        );
                    }
                    let mut labels = labels(&tree);
                    let mut caption = caption.to_owned();
                    if runtime && reopen == Reopen::RecheckOwner {
                        // Its card is the one at the message box.
                        caption = unproven_guidance(Some("Send again"), valid_recipe, here);
                    }
                    // A runtime puts any other on its failure incident.
                    let incident_tree;
                    if runtime && !reopen.agent_may_still_run() {
                        let target = chat_runtime(&app, card).target;
                        let runtime = app.chat_runtime_mut(target).unwrap();
                        runtime.refresh_failure_ui();
                        let incident = runtime.failure_ui.incidents.last().unwrap();
                        incident_tree = frame(runtime.failure_view(incident), width, None).0;
                        labels.extend(self::labels(&incident_tree));
                    }
                    let case = format!(
                        "{reopen:?}, fresh={valid_recipe}, runtime={runtime}, inspector={inspector}, width={width}: {labels:?}"
                    );
                    assert!(labels.contains(&headline), "{case}");
                    assert!(labels.contains(&caption.as_str()), "{case}");
                    assert!(
                        labels.iter().all(|label| !label.contains("Resume chat")),
                        "{case}"
                    );
                }
            }
        }
    }
    // Every other recovery has an action of its own and is no refusal kind.
    for recovery in [
        chat::Recovery::Account(None),
        chat::Recovery::Retry,
        chat::Recovery::Busy,
        chat::Recovery::Unresponsive,
        chat::Recovery::Unreached,
        chat::Recovery::Capacity,
        chat::Recovery::Fresh,
    ] {
        assert_eq!(Reopen::of(recovery), None, "{recovery:?}");
    }
}

/// Run the actual abandoned Fresh task in an isolated process: no daemon can
/// provide a receipt for the captured pair. Generic legacy cleanup would
/// incorrectly report success here, before any replacement could be guarded.
#[test]
fn blocked_fresh_abandoned_cleanup_keeps_captured_pair_receipt_required() {
    const CHILD: &str = "CAGENTS_TEST_ABANDONED_FRESH_CLOSE";
    let Some(directory) = std::env::var_os(CHILD) else {
        let directory = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "app::chat_ui::blocked_recovery_tests::blocked_fresh_abandoned_cleanup_keeps_captured_pair_receipt_required",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, directory.path())
            .env("XDG_RUNTIME_DIR", directory.path().join("runtime"))
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .env("XDG_STATE_HOME", directory.path().join("state"))
            .env("XDG_CACHE_HOME", directory.path().join("cache"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated abandoned Fresh task failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    assert!(close_fresh_conversation(Ok(crate::device::registry().primary()), None, None).is_err());
    let socket = crate::terminal::ipc::daemon_socket_path().unwrap();
    assert!(socket.starts_with(directory.join("runtime")));
    assert!(!socket.exists());
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = tests::live_chat_for_provider(&mut app, Provider::Claude, Some(KNOWN_THREAD));
    let target = chat_runtime(&app, card).target;
    let mut source = chat_runtime(&app, card).session.clone();
    source.native_continuity = chat::NativeContinuity::ReconnectOnly;
    source.owned_codex_listener = None;
    let proof = source.proof.clone().unwrap();
    source.terminal = Some(Box::new(crate::model::TerminalSession {
        id: source.id,
        launch: source.launch.recipe.clone(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Live {
            host_session_id: proof.host_session_id,
            boot_id: proof.boot_id,
            host_incarnation: proof.host_incarnation,
        },
    }));
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(source.clone());
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.session = source.clone();
    runtime.start_blocked = Some(blocked_recovery::Reopen::Unproven);
    Arc::make_mut(&mut runtime.snapshot).exited = true;
    // Close consults the attached client's publication even while another
    // operation is pending; establish the same stopped pair there too.
    runtime.connection = Connection::Live(Arc::new(ClientHandle::fixture(
        source.clone(),
        runtime.snapshot.as_ref().clone(),
    )));
    assert!(app.chat_offers_fresh_conversation(card));
    drop(app.begin_fresh_conversation(card));
    let closing = fresh_close_request(&app, card);
    drop(app.update(Message::CloseCard(card)));
    assert!(!app.chat_close_dialog_visible());
    assert!(app.chat_ui.abandoned.contains_key(&closing.0));
    let task = app.finish_fresh_conversation(
        closing.0,
        closing.1,
        closing.2,
        Err("initial exact close refused".into()),
    );
    use cosmic::iced::futures::StreamExt;
    let message = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut stream = cosmic::iced::runtime::task::into_stream(task).unwrap();
                while let Some(action) = stream.next().await {
                    if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(
                        message @ Message::ChatUi(Action::Retired(..)),
                    )) = action
                    {
                        return message;
                    }
                }
                panic!("abandoned Fresh cleanup produced no retirement result");
            })
            .await
            .expect("abandoned Fresh cleanup did not finish")
        });
    let Message::ChatUi(Action::Retired(retired, ref result)) = message else {
        unreachable!()
    };
    assert!(
        result.is_err(),
        "abandoned Fresh must not treat missing daemon as a captured pair close receipt"
    );
    assert!(app.chat_ui.retiring.contains(&retired));
    drop(app.update(message));
    assert!(!app.chat_ui.retiring.contains(&retired));
    assert!(app.notices.entries.iter().any(|entry| {
        entry
            .notice
            .message
            .starts_with("Couldn't confirm that a closed chat stopped")
    }));
    assert!(!app.card_state(card).unwrap().existence.is_open());
    assert!(
        matches!(&app.card_state(card).unwrap().kind, CardKind::Chat(current) if current == &source)
    );
    assert!(
        !app.chat_ui
            .phases
            .values()
            .any(|phase| matches!(phase, Phase::Starting(_)))
    );
}

/// Closing an open agent's conversation retires the agent and its pane, so a
/// blocked agent pane offers Close rather than a Fresh with no card to start in.
#[test]
fn a_blocked_agent_pane_offers_close_but_not_fresh() {
    for runtime in [false, true] {
        for by_card in [false, true] {
            let (mut app, card) = blocked_app(true, true, runtime);
            assert!(app.chat_offers_fresh_conversation(card));
            let source = app.chat_return_session(card).unwrap();
            let mut agent = crate::app::channel_ui::close_tests::agent(&source);
            if by_card {
                agent.id = crate::model::AgentId::from_uuid(card.as_uuid());
                agent.session = None;
            }
            app.workspace_model.agents.push(agent.clone());
            assert!(
                !app.chat_offers_fresh_conversation(card),
                "runtime {runtime}, by card {by_card}"
            );
            let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
            let labels = a11y_nodes(&tree)
                .filter(|node| node.node().role() == Role::Button && !node.node().is_hidden())
                .filter_map(|node| node.node().label().map(str::to_owned))
                .collect::<Vec<_>>();
            assert!(!labels.iter().any(|label| label == "Start a new chat"));
            assert!(
                labels.iter().any(|label| label.starts_with("Close")),
                "{labels:?}"
            );
            app.workspace_model.agents[0].closed = true;
            assert!(
                app.chat_offers_fresh_conversation(card),
                "a closed agent owns nothing"
            );
        }
    }
}

/// An agent that may still run keeps its pane. The new chat opens beside it,
/// with the unsent message, and starts nothing by itself.
#[test]
fn an_agent_that_may_still_run_offers_a_new_chat_beside_its_pane() {
    let (mut app, card) =
        blocked_app_with(true, true, true, blocked_recovery::Reopen::AfterRestart);
    let source = app.chat_return_session(card).unwrap();
    app.workspace_model
        .agents
        .push(crate::app::channel_ui::close_tests::agent(&source));
    let offered = buttons(&app, card);
    assert!(
        offered.contains(&("Start a new chat".to_owned(), true)),
        "{offered:?}"
    );
    let before = app.cards.keys().copied().collect::<HashSet<_>>();
    drop(app.handle_chat_ui(Action::StartFresh(card)));
    let opened = app
        .cards
        .keys()
        .copied()
        .filter(|card| !before.contains(card))
        .collect::<Vec<_>>();
    let [new] = opened[..] else {
        panic!("{} new panes", opened.len());
    };
    let fresh = chat_runtime(&app, new);
    assert!(fresh.is_draft());
    assert_ne!(fresh.session.id, source.id);
    assert_eq!(fresh.session.launch.session_id, None);
    assert_eq!(fresh.composer.text().trim_end(), "Keep this unsent note.");
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(chat_runtime(&app, card).composer.text().trim().is_empty());
    assert!(app.chat_ui.attempt(card).is_none());
    assert!(!app.workspace_model.agents[0].closed);
}

/// The refusal is one card at the message box: nothing in the transcript, no
/// line of warning and no Close. What it says of the message is as the box is.
#[test]
fn an_agent_that_may_still_run_is_told_of_by_one_card() {
    use blocked_recovery::{Reopen, unproven_guidance, unproven_headline};
    for resumed in [false, true] {
        let (mut app, card) = blocked_app_with(true, true, true, Reopen::RecheckOwner);
        let runtime = chat_runtime_mut(&mut app, card);
        runtime.set_disconnected(!resumed);
        runtime.resume_failed = resumed;
        runtime.refresh_failure_ui();
        assert!(
            runtime
                .failure_ui
                .incidents
                .iter()
                .all(|it| it.active_recovery)
        );
        let provider = runtime.session.launch.provider;
        for (written, unsent) in [("Sent", true), ("", false), ("Another", false)] {
            let runtime = chat_runtime_mut(&mut app, card);
            runtime.replace_draft(text_editor::Content::with_text(written));
            if unsent {
                runtime.unsent_by_start = Some(runtime.revision);
            }
            let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
            let labels = labels(&tree);
            for (said, times) in [(unsent, 1), (!unsent, 0)] {
                let headline = unproven_headline(provider, said);
                assert_eq!(
                    labels.iter().filter(|label| **label == headline).count(),
                    times,
                    "{labels:?}"
                );
            }
            let guidance = unproven_guidance(Some("Send again"), true, "this computer");
            assert!(labels.contains(&guidance.as_str()), "{labels:?}");
            assert!(
                labels
                    .iter()
                    .filter(|label| !label.starts_with("Show technical details"))
                    .all(|label| !label.contains("restart")),
                "a restart is only spoken of under Details: {labels:?}"
            );
            let offered = buttons(&app, card);
            let named = |name: &str| offered.iter().any(|(label, _)| label == name);
            assert!(named("Start a new chat"), "{offered:?}");
            assert!(!named("Close") && !named("Try again"), "{offered:?}");
        }
        assert!(
            chat_runtime(&app, card).blocked_until(true).is_none(),
            "the empty box takes a message, which looks again"
        );
    }
}

/// The agent can have ended since, so sending asks again. Refused once more,
/// the message is back in the box and the card says why.
#[test]
fn sending_looks_again_whether_the_agent_still_runs() {
    for resumed in [false, true] {
        let (mut app, card) =
            blocked_app_with(true, true, true, blocked_recovery::Reopen::RecheckOwner);
        let target = chat_runtime(&app, card).target;
        let runtime = chat_runtime_mut(&mut app, card);
        // Its pane couldn't connect, or a resume of it failed.
        runtime.resume_failed = resumed;
        runtime.set_disconnected(!resumed);
        if !resumed {
            runtime.connect.fail();
        }
        assert_eq!(app.composer_send_refusal(target), None);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = tests::chat_runtime_attempt(&app, card);
        assert_eq!(chat_runtime(&app, card).start_blocked, None);
        tests::answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure {
                message: chat::unproven_owner_refusal(Provider::Codex, chat::Unproven::Unread),
                recovery: chat::Recovery::RecheckOwner,
            }),
        );
        let runtime = chat_runtime(&app, card);
        assert!(runtime.agent_may_still_run());
        assert_eq!(runtime.composer.text().trim_end(), "Keep this unsent note.");
        assert_eq!(runtime.composer_note(), None);
        assert!(runtime.unsent_by_start.is_some(), "its card says so");
        assert!(
            app.chat_ui.attempt(card).is_none(),
            "nothing asks by itself"
        );
    }
}

/// A pane that explains why its conversation couldn't open does not also
/// invite a first message, as if the conversation were simply empty.
#[test]
fn a_failed_empty_pane_does_not_invite_a_first_message() {
    const INVITATION: &str = "Your chat appears here. Send a message to begin.";
    let (mut app, card) = blocked_app(true, true, true);
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.replace_draft(text_editor::Content::new());
    runtime.refresh_failure_ui();
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert!(labels(&tree).contains(&blocked_recovery::HEADLINE));
    assert!(!labels(&tree).contains(&INVITATION));

    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.start_blocked = None;
    runtime.error = None;
    runtime.refresh_failure_ui();
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert!(
        labels(&tree).contains(&INVITATION),
        "an empty healthy pane still invites one"
    );
}

/// A saved conversation that couldn't reopen says its draft is kept, so its
/// Close asks before discarding typed text, as a blocked first message does.
#[test]
fn closing_a_blocked_saved_conversation_asks_before_discarding_its_draft() {
    let (mut app, card) = blocked_app(true, true, true);
    assert!(!chat_runtime(&app, card).is_draft());
    drop(app.update(Message::CloseCard(card)));
    assert!(app.chat_close_dialog_visible());
    let (tree, mut cancel) = frame(app.chat_close_dialog(), 900.0, Some("Cancel"));
    assert!(labels(&tree).contains(&"Discard this message?"));
    drop(app.update(cancel.pop().unwrap()));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert_eq!(
        chat_runtime(&app, card).composer.text(),
        "Keep this unsent note."
    );

    let target = chat_runtime(&app, card).target;
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::new());
    assert_eq!(
        app.blocked_draft_discard(card),
        None,
        "nothing typed, nothing to ask"
    );
}

/// The restart caption promises the unsent message comes back with the
/// conversation: it is saved with the workspace whether the refusal left a
/// runtime or a failed card, and the next start's restore puts it back.
#[test]
fn a_restart_blocked_draft_is_saved_and_returns_with_the_restore() {
    for runtime in [true, false] {
        let (mut app, card) =
            blocked_app_with(true, true, runtime, blocked_recovery::Reopen::AfterRestart);
        let source = match &app.card_state(card).unwrap().kind {
            CardKind::Chat(source) => source.clone(),
            other => panic!("the card is a chat: {other:?}"),
        };
        let saved = app.persistent_workspace();
        assert_eq!(
            saved.chat_drafts.get(&card).map(String::as_str),
            Some("Keep this unsent note."),
            "runtime: {runtime}"
        );

        // The next start: only what was saved, and this card's restore.
        app.chat_forget(card);
        app.chat_ui.blocked_starts.remove(&card);
        app.cards.insert(card, CardRuntime::Loading);
        app.chat_ui.drafts = saved.chat_drafts.clone();
        drop(app.open_chat(card, source.clone(), chat::Intent::Restore));
        let attempt = chat_runtime_attempt(&app, card);
        let restored = Snapshot {
            ready: true,
            session_id: source.launch.session_id.clone(),
            native_continuity: source.native_continuity.clone(),
            ..Snapshot::default()
        };
        answer_start(
            &mut app,
            attempt,
            Ok(Arc::new(ClientHandle::fixture(source, restored))),
        );
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note.",
            "runtime: {runtime}"
        );
    }
}

/// A paste still arriving disables Fresh where it is, rather than withdrawing
/// it and moving Close under the pointer.
#[test]
fn a_pending_paste_disables_fresh_in_place() {
    let (mut app, card) = blocked_app(true, true, true);
    let target = chat_runtime(&app, card).target;
    let _ticket = app
        .chat_runtime_mut(target)
        .unwrap()
        .begin_attachment_insert();
    assert!(app.chat_offers_fresh_conversation(card));
    let stopped = chat_runtime(&app, card).stopped(false, false);
    assert!(matches!(
        stopped.primary,
        Some(("Start a new chat", stopped::Press::StartFresh, false))
    ));
    assert!(matches!(
        stopped.secondary,
        Some(("Close", stopped::Press::Close, true))
    ));
    drop(app.handle_chat_ui(Action::StartFresh(card)));
    assert!(
        !app.chat_ui.phases.contains_key(&card),
        "nothing closes mid-paste"
    );
}

/// While a chat closes, its unsent draft stays in the composer, read-only but
/// selectable. It is the composer's own editor, which shapes only the rows it
/// shows, not a text copy of the draft that shaped all of it at once (#2973).
#[test]
fn a_closing_chat_keeps_its_draft_in_the_read_only_composer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = live_chat(&mut app, Some(KNOWN_THREAD));
    let target = chat_runtime(&app, card).target;
    let draft = "A line of a long unsent draft.\n".repeat(2_000);
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::with_text(&draft));
    let composer = |tree: &A11yTree| {
        a11y_nodes(tree)
            .filter(|node| {
                node.node().role() == Role::MultilineTextInput
                    && node.node().label() == Some("Message")
            })
            .map(|node| (node.node().is_read_only(), node.node().is_disabled()))
            .collect::<Vec<_>>()
    };
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert_eq!(composer(&tree), [(false, false)], "an editable draft");

    app.chat_ui.phases.insert(
        card,
        Phase::Closing {
            target,
            restart: None,
        },
    );
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert_eq!(
        composer(&tree),
        [(true, false)],
        "the same draft, read-only"
    );
    assert!(
        !labels(&tree)
            .iter()
            .any(|label| label.contains("A line of a long unsent draft.")),
        "no text copy of the draft"
    );

    // It can still be selected and copied, but not changed.
    drop(app.handle_chat_ui(Action::ReadComposer(target, text_editor::Action::SelectAll)));
    drop(app.handle_chat_ui(Action::ReadComposer(
        target,
        text_editor::Action::Edit(text_editor::Edit::Delete),
    )));
    let composer_text = &chat_runtime(&app, card).composer;
    assert_eq!(composer_text.text(), draft);
    assert_eq!(composer_text.selection().as_deref(), Some(draft.as_str()));

    // An empty one has nothing to select or copy, so it takes no focus and
    // shows no caret that would invite typing (#3478).
    app.chat_runtime_mut(target)
        .unwrap()
        .replace_draft(text_editor::Content::new());
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    assert!(
        composer(&tree).iter().all(|&(_, disabled)| disabled),
        "{:?}",
        composer(&tree)
    );
}

fn startup(state: &str) -> Result<crate::terminal::ipc::StartupState, update_recovery::Unanswered> {
    use crate::terminal::ipc::StartupState;
    match state {
        "restoring" => Ok(StartupState::Restoring { awaiting: 1 }),
        "held" => Ok(StartupState::Retained {
            detail: "Codex server did not open its local socket within 15 seconds".into(),
        }),
        "ready" => Ok(StartupState::Ready),
        _ => Err(update_recovery::Unanswered {
            reason: "the daemon socket is gone".into(),
            away: false,
        }),
    }
}

fn update_refusal() -> chat::StartFailure {
    chat::StartFailure {
        message: format!(
            "{}: Original terminal ownership is awaiting its startup outcome",
            chat::STARTUP_RECOVERY_REFUSAL
        ),
        recovery: chat::Recovery::UpdateRecovery,
    }
}

/// Every label on the pane, with a runtime's failure incident, whose
/// headline is drawn apart from the card.
fn pane_labels(app: &mut Cagents, card: CardId) -> Vec<String> {
    let mut labels: Vec<String> = labels(&frame(app.card_view(card, true, false), 1200.0, None).0)
        .into_iter()
        .map(str::to_owned)
        .collect();
    if let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) {
        let target = runtime.target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.refresh_failure_ui();
        if let Some(incident) = runtime.failure_ui.incidents.last() {
            labels.extend(
                self::labels(&frame(runtime.failure_view(incident), 1200.0, None).0)
                    .into_iter()
                    .map(str::to_owned),
            );
        }
    }
    labels
}

pub(super) fn buttons(app: &Cagents, card: CardId) -> Vec<(String, bool)> {
    let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
    a11y_nodes(&tree)
        .filter(|node| node.node().role() == Role::Button && !node.node().is_hidden())
        .filter_map(|node| Some((node.node().label()?.to_owned(), !node.node().is_disabled())))
        .collect()
}

/// A saved conversation the daemon refused while it restores, or holds, an
/// update's restore says which, keeps its way back, and offers neither a
/// retry that would meet the same refusal nor a new conversation in its
/// place. It reopens by itself once the daemon says it is ready.
#[test]
fn a_conversation_refused_by_the_update_restore_says_which_and_reopens_after_it() {
    use blocked_recovery::{Reopen, UPDATE_HEADLINE};
    for runtime in [false, true] {
        let (mut app, card) = blocked_app_with(true, true, runtime, Reopen::UpdateRecovery);
        for (state, wait) in [
            ("restoring", UpdateWait::Restoring),
            ("held", UpdateWait::Held),
        ] {
            drop(app.update_recovery_answered(startup(state)));
            let case = format!("runtime={runtime}, {state}");
            assert!(app.chat_retry_blocked(card), "{case}");
            assert!(!app.chat_offers_fresh_conversation(card), "{case}");
            let labels = pane_labels(&mut app, card);
            if wait == UpdateWait::Restoring {
                // A restore under way is no failure, and says so once: the
                // line above the box, which says why it takes no message.
                assert!(
                    labels.iter().any(|l| l == update_recovery::RESTORING_TITLE),
                    "{case}: {labels:?}"
                );
                assert!(
                    !labels.iter().any(|l| l == UPDATE_HEADLINE),
                    "{case}: {labels:?}"
                );
                assert!(
                    !labels.iter().any(|l| l.contains("still reopening")),
                    "{case}: {labels:?}"
                );
                // Its status says the same, not that it lost its connection.
                if runtime {
                    assert_eq!(
                        chat_runtime(&app, card).conversation_status(false),
                        (
                            Some(Icon::AgentWorking),
                            update_recovery::RESTORING_TITLE.to_owned()
                        ),
                        "{case}"
                    );
                }
            } else {
                assert!(
                    labels.iter().any(|l| l == UPDATE_HEADLINE),
                    "{case}: {labels:?}"
                );
                assert!(
                    labels.iter().any(|l| *l == wait.guidance(false)),
                    "{case}: {labels:?}"
                );
            }
            let buttons = buttons(&app, card);
            assert!(
                buttons.iter().all(
                    |(label, _)| !label.starts_with("Try again") && label != "Start a new chat"
                ),
                "{case}: {buttons:?}"
            );
            assert!(
                buttons
                    .iter()
                    .any(|(label, enabled)| label.starts_with("Close") && *enabled),
                "{case}: {buttons:?}"
            );
        }

        // A daemon that cannot be asked proves nothing either way: trying
        // again is the reader's to choose.
        drop(app.update_recovery_answered(startup("unreachable")));
        assert!(!app.chat_retry_blocked(card), "runtime={runtime}");
        let labels = pane_labels(&mut app, card);
        assert!(
            labels
                .iter()
                .any(|l| *l == UpdateWait::Unconfirmed.guidance(false)),
            "runtime={runtime}: {labels:?}"
        );
        let retry = if runtime {
            "Try again"
        } else {
            "Try again: Chat"
        };
        assert!(
            buttons(&app, card)
                .iter()
                .any(|(label, enabled)| label == retry && *enabled),
            "runtime={runtime}: {:?}",
            buttons(&app, card)
        );

        // A Held answer again, then Ready: the release is its own action.
        drop(app.update_recovery_answered(startup("held")));
        drop(app.update_recovery_answered(startup("ready")));
        assert!(app.chat_ui.attempt(card).is_none(), "runtime={runtime}");
        drop(app.update(Message::ChatUi(Action::UpdateRecoveryReady)));
        let attempt = app
            .chat_ui
            .attempt(card)
            .unwrap_or_else(|| panic!("runtime={runtime}: Ready reopens it"));
        assert_eq!(
            attempt.session.launch.session_id.as_deref(),
            Some(KNOWN_THREAD),
            "runtime={runtime}"
        );
        if runtime {
            assert_eq!(chat_runtime(&app, card).start_blocked, None);
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "Keep this unsent note."
            );
        } else {
            assert!(!app.chat_ui.blocked_starts.contains_key(&card));
        }
    }
}

/// A first message refused while the daemon restores an update stays in
/// its box, where Send says why it waits rather than meet the same refusal,
/// and can go again, not sent on the reader's behalf, once the daemon says
/// it is ready.
#[test]
fn a_first_message_refused_by_the_update_restore_waits_for_it() {
    use blocked_recovery::UPDATE_DRAFT_HEADLINE;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let storage = tempfile::tempdir().unwrap();
    let (writer, _) = crate::session::SessionRuntime::open(
        storage.path().join("update-recovery.sqlite3"),
        crate::model::BootId::new("update-recovery-test"),
    )
    .unwrap();
    app.session = Some(writer);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    tests::write(&mut app, card, "Keep this unsent note.");
    tests::submit(&mut app, card);
    let attempt = tests::chat_runtime_attempt(&app, card);
    tests::answer_start(&mut app, attempt, Err(update_refusal()));
    let target = chat_runtime(&app, card).target;
    // The refusal itself says the restore stood: nothing offers to send
    // again before the daemon has been asked.
    assert_eq!(chat_runtime(&app, card).update_wait, UpdateWait::Restoring);
    assert!(
        app.status
            .as_ref()
            .is_none_or(|notice| !notice.message.contains("Could not")),
        "the pane explains itself; no notice says it failed"
    );

    for (state, wait) in [
        ("restoring", UpdateWait::Restoring),
        ("held", UpdateWait::Held),
    ] {
        drop(app.update_recovery_answered(startup(state)));
        let labels = pane_labels(&mut app, card);
        let headline = if wait == UpdateWait::Restoring {
            update_recovery::RESTORING_TITLE
        } else {
            UPDATE_DRAFT_HEADLINE
        };
        assert!(labels.iter().any(|l| l == headline), "{state}: {labels:?}");
        assert!(
            labels.iter().any(|l| *l == wait.guidance(true)),
            "{state}: {labels:?}"
        );
        assert!(
            buttons(&app, card)
                .iter()
                .all(|(label, _)| label != "Send again"),
            "{state}"
        );
        drop(app.handle_chat_ui(Action::SendAgain(target)));
        assert!(
            app.chat_ui.attempt(card).is_none(),
            "{state}: a forged Send again"
        );
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        assert!(app.chat_ui.attempt(card).is_none(), "{state}: Send");
        assert!(
            chat_runtime(&app, card)
                .composer_note()
                .is_some_and(|note| note.ends_with("Your message is kept.")),
            "{state}: Send says why it waits"
        );
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note."
        );
    }

    // Unanswered, the reader may send it again themselves.
    drop(app.update_recovery_answered(startup("unreachable")));
    let labels = pane_labels(&mut app, card);
    assert!(
        labels
            .iter()
            .any(|l| *l == UpdateWait::Unconfirmed.guidance(true)),
        "{labels:?}"
    );
    let (_, mut send) = frame(app.card_view(card, true, false), 1200.0, Some("Send again"));
    let send = app.update(send.pop().unwrap());
    let (target, attempt, result) = super::first_start_checkpoint_tests::checkpoint(send);
    assert!(result.is_ok(), "real Send again checkpoint: {result:?}");
    drop(app.draft_start_checkpointed(target, attempt, result));
    assert!(app.chat_ui.attempt(card).is_some(), "Send again starts it");
}

#[test]
fn a_first_message_gets_its_send_back_once_the_update_restore_finishes() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    tests::write(&mut app, card, "Keep this unsent note.");
    tests::submit(&mut app, card);
    let attempt = tests::chat_runtime_attempt(&app, card);
    tests::answer_start(&mut app, attempt, Err(update_refusal()));
    drop(app.update_recovery_answered(startup("held")));
    drop(app.update_recovery_answered(startup("ready")));
    drop(app.update(Message::ChatUi(Action::UpdateRecoveryReady)));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.start_blocked, None);
    assert_eq!(runtime.error, None);
    assert_eq!(runtime.composer.text(), "Keep this unsent note.");
    assert!(
        app.chat_ui.attempt(card).is_none(),
        "nothing is sent for the reader"
    );
    assert!(
        buttons(&app, card)
            .iter()
            .any(|(label, enabled)| label.starts_with("Send message") && *enabled),
        "{:?}",
        buttons(&app, card)
    );
    let target = chat_runtime(&app, card).target;
    assert_eq!(app.composer_send_refusal(target), None, "Send sends again");
}

#[test]
fn update_recovery_rearms_and_releases_waiting_panes_under_a_dialog_or_menu() {
    use iced::futures::{Stream, StreamExt};
    use iced::runtime::{Action as RuntimeAction, task::into_stream};

    async fn recovery_message(
        mut stream: impl Stream<Item = RuntimeAction<cosmic::Action<Message>>> + Unpin,
    ) -> Message {
        tokio::time::timeout(Duration::from_secs(15), async {
            while let Some(message) = stream.next().await {
                if let RuntimeAction::Output(cosmic::Action::App(
                    message @ Message::ChatUi(
                        Action::UpdateRecoveryDue | Action::UpdateRecoveryReady,
                    ),
                )) = message
                {
                    return message;
                }
            }
            panic!("the watch finished without a recovery message");
        })
        .await
        .expect("the watch must produce a recovery message")
    }

    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    for dialog in [true, false] {
        let (mut app, card) =
            blocked_app_with(true, true, true, blocked_recovery::Reopen::UpdateRecovery);
        let focus = app.workspace.focused();
        drop(app.watch_update_recovery());
        if dialog {
            app.device_ui.open = true;
            assert!(app.modal_is_open());
        } else {
            drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNewTab)));
            assert!(app.chrome_ui.is_open());
            assert!(!app.modal_is_open());
        }

        let mut watch = into_stream(app.update(Message::ChatUi(Action::UpdateRecoveryAnswered(
            startup("restoring"),
        ))))
        .expect("restoring schedules another question");
        let ready = || Message::ChatUi(Action::UpdateRecoveryAnswered(startup("ready")));

        // Keep the timer and reply path running even while the window is
        // preparing for an update. Reopen only once that preparation ends.
        for prepared in [true, false] {
            app.window_exit.update_prepared = prepared;
            let due = executor.block_on(recovery_message(&mut watch));
            assert!(matches!(&due, Message::ChatUi(Action::UpdateRecoveryDue)));
            assert!(
                into_stream(app.update(due)).is_some(),
                "ask the background service"
            );
            assert!(
                into_stream(app.watch_update_recovery()).is_none(),
                "a question is already in flight"
            );
            // Supply the reply without running the socket request. It also
            // schedules the next poll while the pane is still waiting.
            watch = into_stream(app.update(ready())).expect("ready queues a release");
            let release = executor.block_on(recovery_message(&mut watch));
            assert!(matches!(
                &release,
                Message::ChatUi(Action::UpdateRecoveryReady)
            ));
            drop(app.update(release));
            assert_eq!(app.waits_on_update_recovery(), prepared);
            assert_eq!(app.chat_ui.attempt(card).is_none(), prepared);
        }

        assert_eq!(app.workspace.focused(), focus);
        assert_eq!(app.modal_is_open(), dialog);
        assert_eq!(app.chrome_ui.is_open(), !dialog);
    }
}

/// A refused conversation can't send, and says so (#2905), but the reader may
/// be in the middle of a message when it is refused: they write on, and the
/// message goes once the chat is open again (#11793).
#[test]
fn a_refused_conversation_lets_its_message_be_written_on() {
    let composer = |app: &Cagents, card| {
        let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
        a11y_nodes(&tree)
            .filter(|node| {
                node.node().role() == Role::MultilineTextInput
                    && node.node().label() == Some("Message")
            })
            .map(|node| node.node().is_read_only())
            .collect::<Vec<_>>()
    };
    for reopen in [
        blocked_recovery::Reopen::Unproven,
        blocked_recovery::Reopen::RecheckOwner,
        blocked_recovery::Reopen::AfterRestart,
        blocked_recovery::Reopen::UpdateRecovery,
        blocked_recovery::Reopen::UpdateStopped,
    ] {
        let (app, card) = blocked_app_with(true, true, true, reopen);
        assert_eq!(composer(&app, card), [false], "{reopen:?}");
        assert_eq!(
            chat_runtime(&app, card).composer.text(),
            "Keep this unsent note."
        );
    }

    let mut app = crate::app::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);
    let card = tests::draft_chat(&mut app);
    tests::write(&mut app, card, "Keep this unsent note.");
    tests::submit(&mut app, card);
    let attempt = tests::chat_runtime_attempt(&app, card);
    tests::answer_start(&mut app, attempt, Err(update_refusal()));
    assert_eq!(
        composer(&app, card),
        [false],
        "a first message stays editable"
    );
}

/// A saved pane its workspace has not admitted says that it waits on the
/// update when that is why, and otherwise only that it reopens when the
/// workspace reconnects. Neither offers a reopen from history, nor speaks of
/// a draft where nothing is unsent.
#[test]
fn a_saved_pane_waiting_for_its_workspace_says_whether_the_update_holds_it() {
    for ((state, title), unsent) in [
        (None, None),
        (Some("restoring"), Some(update_recovery::RESTORING_TITLE)),
        (Some("held"), Some(update_recovery::HELD_TITLE)),
        (Some("ready"), None),
    ]
    .into_iter()
    .flat_map(|state| [(state, true), (state, false)])
    {
        let (mut app, card) = blocked_app(true, true, true);
        if !unsent {
            let target = chat_runtime(&app, card).target;
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::new());
        }
        let CardKind::Chat(session) = app.card_state(card).unwrap().kind.clone() else {
            unreachable!()
        };
        app.chat_forget(card);
        app.await_shared_chat_admission(card, session);
        assert!(app.chat_awaiting_admission(card));
        if let Some(state) = state {
            drop(app.update_recovery_answered(startup(state)));
        }
        let labels = pane_labels(&mut app, card);
        let wait = chat_runtime(&app, card).update_wait;
        let (expected_title, explanation) = wait.admission(None, unsent);
        assert_eq!(expected_title, title, "{state:?}");
        if let Some(title) = title {
            assert!(labels.iter().any(|l| l == title), "{state:?}: {labels:?}");
        }
        assert!(labels.contains(&explanation), "{state:?}: {labels:?}");
        // A draft is spoken of, shown and offered to copy only where one is.
        for said in ["Your unsent draft is kept here.", "Saved draft"] {
            assert_eq!(
                labels.iter().any(|l| l.contains(said)),
                unsent,
                "{state:?}: {labels:?}"
            );
        }
        assert!(
            labels.iter().all(|l| !l.contains("from history")),
            "{state:?}: {labels:?}"
        );
    }
}

/// A bare repository keeps its worktrees inside, as a folder project keeps
/// its agents, and is known by its name or by what Git keeps in it.
#[test]
fn a_closed_bare_repository_reopens_as_one() {
    use crate::model::ProjectKind;
    let root = tempfile::tempdir().unwrap();
    let (bare, folder) = (root.path().join("bare"), root.path().join("folder"));
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    for (repository, directory, kind) in [
        (bare.clone(), bare.join("main"), ProjectKind::Git),
        (
            root.path().join("shop.git"),
            root.path().join("shop.git/main"),
            ProjectKind::Git,
        ),
        (
            root.path().join("shop/.git"),
            root.path().join("shop"),
            ProjectKind::Git,
        ),
        (folder.clone(), folder.join("notes"), ProjectKind::Folder),
    ] {
        assert_eq!(
            blocked_recovery::closed_project_kind(&repository, &directory),
            kind,
            "{}",
            repository.display()
        );
    }
}

/// An agent whose own project closed while another project shows it can't be
/// started there. Its pane says so and offers Reopen project, which opens the
/// project and, once the registry holds it, repeats the start it refused.
#[test]
fn an_agent_whose_project_closed_reopens_it_and_starts_again() {
    use crate::app::workspace_model_sync::{ModelUpdate, test_model_channel};
    use crate::workspace_model::{ModelEdit, ModelProject};
    use blocked_recovery::Reopen;

    let repository = PathBuf::from("/repo/shop/.git");
    let close_project = |app: &mut Cagents, card| {
        let mut agent = crate::app::channel_ui::close_tests::agent(
            &app.chat_return_session(card).expect("the agent's chat"),
        );
        agent.spec.target.repository.clone_from(&repository);
        agent.spec.target.directory = "/repo/shop".into();
        app.workspace_model.identity = uuid::Uuid::new_v4();
        app.workspace_model.agents.push(agent);
        app.workspace_model.closed_projects.push(repository.clone());
    };

    // Only the daemon's own reason is read as this one, and only while the
    // project is closed. Any other refusal keeps its explanation. A managed
    // Codex reconnect gives the reason as one that may pass, after what the
    // client says did not reopen.
    let closed_refusal = "The target project is not open";
    let wrapped_refusal = format!("The conversation could not be reattached. {closed_refusal}");
    let project_closed = Some(Reopen::ProjectClosed(chat::Intent::RetryStart));
    for (closed, message, recovery, expected) in [
        (
            true,
            closed_refusal,
            chat::Recovery::Blocked,
            project_closed,
        ),
        (true, closed_refusal, chat::Recovery::Retry, project_closed),
        (
            true,
            wrapped_refusal.as_str(),
            chat::Recovery::Retry,
            project_closed,
        ),
        (
            true,
            "fixture: refused",
            chat::Recovery::Blocked,
            Some(Reopen::Unproven),
        ),
        (true, "fixture: refused", chat::Recovery::Retry, None),
        (
            false,
            closed_refusal,
            chat::Recovery::Blocked,
            Some(Reopen::Unproven),
        ),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some(KNOWN_THREAD));
        let session = chat_runtime(&app, card).session.clone();
        drop(app.start_chat(card, session, chat::Intent::RetryStart, None, false));
        if closed {
            close_project(&mut app, card);
        }
        let attempt = chat_runtime_attempt(&app, card);
        answer_start(
            &mut app,
            attempt,
            Err(chat::StartFailure {
                message: message.into(),
                recovery,
            }),
        );
        let runtime = chat_runtime(&app, card);
        assert_eq!(
            runtime.start_blocked, expected,
            "{closed} {message} {recovery:?}"
        );
        assert_eq!(runtime.error.as_deref(), Some(message));
    }

    for runtime in [false, true] {
        let case = format!("runtime={runtime}");
        let (mut app, card) = blocked_app_with(
            true,
            true,
            runtime,
            Reopen::ProjectClosed(chat::Intent::RetryStart),
        );
        close_project(&mut app, card);
        let (sender, requests) = test_model_channel();
        app.workspace_model_tx = sender;
        let press = |app: &mut Cagents| {
            let (_, messages) = frame(
                app.card_view(card, true, false),
                1200.0,
                Some("Reopen project"),
            );
            for message in messages {
                drop(app.update(message));
            }
        };

        // A reopen the registry refuses leaves the button to press again.
        press(&mut app);
        let request = requests.try_recv_request().expect("the project reopens");
        assert!(
            matches!(
                &request.edit,
                ModelEdit::ReopenProject { repository: opened, name, kind }
                    if *opened == repository
                        && name == "shop"
                        && *kind == crate::model::ProjectKind::Git
            ),
            "{case}: {:?}",
            request.edit
        );
        assert!(app.chat_ui.attempt(card).is_none(), "{case}");
        let registry = app.workspace_model.identity;
        drop(app.apply_workspace_model_update(ModelUpdate::ReopenFailed {
            reopen: request.reopen.expect("the close it lifts"),
            registry: Some(registry),
            repository: repository.clone(),
            error: "fixture: refused".into(),
        }));
        assert!(app.chat_ui.agent_project_reopens.is_empty(), "{case}");
        assert!(app.chat_ui.attempt(card).is_none(), "{case}");

        press(&mut app);
        assert!(requests.try_recv_request().is_ok(), "{case}");
        app.workspace_model.closed_projects.clear();
        app.workspace_model.projects.push(ModelProject {
            repository: repository.clone(),
            name: "shop".into(),
            kind: crate::model::ProjectKind::Git,
            ordinal: 0,
        });
        drop(app.settle_agent_project_reopens());
        let attempt = app.chat_ui.attempt(card).expect("the agent starts");
        assert_eq!(attempt.intent, chat::Intent::RetryStart, "{case}");
        assert!(app.chat_ui.agent_project_reopens.is_empty(), "{case}");
    }
}

/// A conversation the update stopped says so, offers Reopen conversation as
/// its next step, and offers neither a retry of the restore it refused nor a
/// new conversation in its place. Reopen is an explicit start of the same
/// saved conversation, and the unsent message stays.
#[test]
fn a_conversation_the_update_stopped_offers_reopen_and_reopens_on_request() {
    use blocked_recovery::{REOPEN_LABEL, Reopen, STOPPED_HEADLINE};
    assert_eq!(
        Reopen::of(chat::Recovery::UpdateStopped),
        Some(Reopen::UpdateStopped)
    );
    assert!(!Reopen::UpdateStopped.waits(), "Reopen is the next step");
    for runtime in [false, true] {
        let (mut app, card) = blocked_app_with(true, true, runtime, Reopen::UpdateStopped);
        let case = format!("runtime={runtime}");
        assert!(app.chat_retry_blocked(card), "{case}");
        assert!(!app.chat_offers_fresh_conversation(card), "{case}");
        let labels = pane_labels(&mut app, card);
        assert!(
            labels.iter().any(|l| l == STOPPED_HEADLINE),
            "{case}: {labels:?}"
        );
        let buttons = buttons(&app, card);
        assert!(
            buttons
                .iter()
                .all(|(label, _)| label != "Try again: Chat" && label != "Start a new chat"),
            "{case}: {buttons:?}"
        );
        assert!(
            buttons
                .iter()
                .any(|(label, enabled)| label == REOPEN_LABEL && *enabled),
            "{case}: {buttons:?}"
        );
        assert!(
            buttons
                .iter()
                .any(|(label, enabled)| label.starts_with("Close") && *enabled),
            "{case}: {buttons:?}"
        );
        if runtime {
            assert!(chat_runtime(&app, card).emphasizes_recovery(), "{case}");
        }

        // Retrying the restore would only meet the same refusal.
        drop(app.update(Message::RetryCard(card)));
        assert!(app.chat_ui.attempt(card).is_none(), "{case}");

        let (_, messages) = frame(app.card_view(card, true, false), 1200.0, Some(REOPEN_LABEL));
        for message in messages {
            drop(app.update(message));
        }
        let attempt = app.chat_ui.attempt(card).expect("Reopen starts it");
        assert_eq!(attempt.intent, chat::Intent::Start, "{case}");
        assert_eq!(
            attempt.session.launch.session_id.as_deref(),
            Some(KNOWN_THREAD),
            "{case}"
        );
        if runtime {
            assert_eq!(chat_runtime(&app, card).start_blocked, None, "{case}");
            assert_eq!(
                chat_runtime(&app, card).composer.text(),
                "Keep this unsent note.",
                "{case}"
            );
        } else {
            assert!(!app.chat_ui.blocked_starts.contains_key(&card), "{case}");
        }
    }
}

/// One the update stopped, or its service lost, looks like any other chat: a
/// message reopens it and goes, and Reopen isn't asked for first.
#[test]
fn a_stopped_conversation_is_reopened_by_the_message_sent_to_it() {
    use blocked_recovery::{REOPEN_LABEL, Reopen, STOPPED_HEADLINE};
    for reopen in [Reopen::UpdateStopped, Reopen::DaemonLost] {
        let (mut app, card) = blocked_app_with(true, true, true, reopen);
        let target = chat_runtime(&app, card).target;
        app.chat_runtime_mut(target).unwrap().disconnected = true;
        app.chat_runtime_mut(target).unwrap().refresh_failure_ui();
        let labels = labels(&frame(app.card_view(card, true, false), 1200.0, None).0).join("\n");
        for absent in [REOPEN_LABEL, STOPPED_HEADLINE, "Try again", "Close"] {
            assert!(!labels.contains(absent), "{reopen:?}: {labels}");
        }
        assert_eq!(chat_runtime(&app, card).send_refusal(false), None);
        drop(app.handle_chat_ui(Action::Submit(target, PromptMode::Send)));
        let attempt = app.chat_ui.attempt(card).expect("the message reopens it");
        assert_eq!(
            attempt.session.launch.session_id.as_deref(),
            Some(KNOWN_THREAD)
        );
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.start_blocked, None, "{reopen:?}");
        assert!(
            runtime.idle_resume.is_some() || !runtime.followups.is_empty(),
            "{reopen:?}: the message waits for it"
        );
    }
}

/// A refused conversation keeps its message box for the unsent draft, and
/// its Send says why it sends nothing instead of naming a chord (#2905).
/// Pressing it says so at the composer and keeps the draft (#5237).
#[test]
fn blocked_send_says_why_it_cannot_send() {
    for (reopen, named, valid_recipe, expected) in [
        (
            blocked_recovery::Reopen::Unproven,
            true,
            true,
            blocked_recovery::UNSENDABLE_UNTIL_FRESH,
        ),
        (
            blocked_recovery::Reopen::Unproven,
            false,
            true,
            blocked_recovery::UNSENDABLE,
        ),
        // An update's refusal offers no new conversation in its place.
        (
            blocked_recovery::Reopen::UpdateRecovery,
            true,
            true,
            blocked_recovery::UNSENDABLE_UNTIL_RESTART,
        ),
    ] {
        let (mut app, card) = blocked_app_with(named, valid_recipe, true, reopen);
        assert_eq!(
            app.chat_offers_fresh_conversation(card),
            named && reopen.offers_fresh(),
            "{reopen:?}"
        );
        let (tree, _) = frame(app.card_view(card, true, false), 1200.0, None);
        let send = a11y_nodes(&tree)
            .filter(|node| {
                node.node().role() == Role::Button
                    && node
                        .node()
                        .label()
                        .is_some_and(|text| text.starts_with("Send message"))
            })
            .collect::<Vec<_>>();
        assert_eq!(send.len(), 1, "{reopen:?}");
        // Pressable even where the draft is read-only: pressed, it says why.
        assert!(!send[0].node().is_disabled(), "{reopen:?}");
        assert_eq!(send[0].node().label(), Some("Send message"));
        // The reason it can't send is read with it, and no chord is offered.
        assert!(
            send[0]
                .node()
                .description()
                .is_some_and(|description| description.contains(expected.placeholder)),
            "{:?}",
            send[0].node().description()
        );
        let draft = chat_runtime(&app, card).composer.text();
        let (_, messages) = frame(
            app.card_view(card, true, false),
            1200.0,
            Some("Send message"),
        );
        assert!(!messages.is_empty(), "{reopen:?}");
        for message in messages {
            drop(app.update(message));
        }
        let runtime = chat_runtime(&app, card);
        assert_eq!(runtime.composer.text(), draft, "{reopen:?}");
        assert!(
            runtime
                .composer_note()
                .is_some_and(|note| note.starts_with(expected.placeholder)),
            "{reopen:?}: {:?}",
            runtime.composer_note()
        );
    }
}
