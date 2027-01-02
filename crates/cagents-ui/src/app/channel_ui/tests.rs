use super::*;
use crate::sidebar::RowDeletion;

fn captured_home() -> crate::workspace_model::ChannelIncarnation {
    crate::workspace_model::ChannelIncarnation {
        registry: uuid::Uuid::new_v4(),
        channel: ChannelId::new(),
        creation_ordinal: 4,
    }
}

fn model_with_empty_channel(
    home: crate::workspace_model::ChannelIncarnation,
) -> crate::workspace_model::WorkspaceModel {
    use crate::workspace_model::views::{Scope, View};
    crate::workspace_model::WorkspaceModel {
        identity: home.registry,
        channels: vec![crate::workspace_model::ModelChannel {
            id: home.channel,
            repository: "/project".into(),
            title: "Work".into(),
            title_source: Default::default(),
            ordinal: home.creation_ordinal,
            checkout: None,
            internal: false,
            agent_title: None,
        }],
        views: vec![View {
            scope: Scope::Channel(home.channel),
            revision: 7,
            panes: vec![],
            retired: vec![],
            chat_pane_successions: Vec::new(),
        }],
        ..Default::default()
    }
}

#[test]
fn deferred_empty_retirement_never_rebinds_to_replacement_registry_or_channel_incarnation() {
    let original = captured_home();
    for current in [
        crate::workspace_model::ChannelIncarnation {
            registry: uuid::Uuid::new_v4(),
            ..original
        },
        crate::workspace_model::ChannelIncarnation {
            creation_ordinal: original.creation_ordinal + 1,
            ..original
        },
        original,
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let (send, received) = test_model_channel();
        app.workspace_model_tx = send;
        app.workspace_model = model_with_empty_channel(current).into();
        app.channel_ui
            .retire_candidates
            .insert(original, Retirement::Closed);
        app.retire_settled_empty_channels();
        if current == original {
            assert_eq!(
                received.try_recv().unwrap(),
                ModelEdit::RetireEmptyChannel {
                    home: original,
                    expected_view_revision: 7,
                }
            );
        } else {
            assert!(
                received.try_recv().is_err(),
                "a delayed old close must not act on a replacement home"
            );
        }
        assert!(app.channel_ui.retire_candidates.is_empty());
    }
}

#[test]
fn close_intent_captures_only_a_confirmed_original_home() {
    let original = captured_home();
    for ordinal in [
        original.creation_ordinal,
        crate::workspace_model::PENDING_ORDINAL,
    ] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.durable.cards[0].id;
        app.workspace_model =
            model_with_empty_channel(crate::workspace_model::ChannelIncarnation {
                creation_ordinal: ordinal,
                ..original
            })
            .into();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id: original.channel,
                project_id: ProjectId::new(),
                title: "Work".into(),
                title_source: Default::default(),
                ordinal,
                shared: true,
                cards: vec![card],
                focused: Some(card),
                checkout: None,
            });
        drop(app.close_emptied_channels(&[card]));
        assert_eq!(
            app.channel_ui.retire_candidates.contains_key(&original),
            ordinal != crate::workspace_model::PENDING_ORDINAL
        );
    }
}

/// Why the last deletion failed can run long; it scrolls, and Cancel and
/// Retry stay in reach at the scaled minimum window.
#[test]
fn deletion_answers_stay_in_reach_beside_a_long_failure() {
    use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
    let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
    drop(app.handle_channel_ui(Action::Delete(channel)));
    app.channel_ui.dialog.as_mut().unwrap().failure = Some(long_message());
    assert_actions_stay_in_reach(
        || super::super::dialog_ui::overlay(app.channel_dialog_view().unwrap(), None, 1.0),
        &["dialog.channel.close", "dialog.channel.confirm"].map(widget::Id::new),
    );
}

/// "Don't ask again" sits across the dialog from the answers, on their line,
/// Deleting is what the person asked for, so Enter does it.
#[test]
fn deletion_opens_on_delete_and_enter_deletes_the_channel() {
    let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
    let opening = app.handle_channel_ui(Action::Delete(channel));
    assert_eq!(
        super::super::tests::focused_element(app.channel_dialog_view().unwrap(), opening),
        Some(confirm_id())
    );
    let message = super::super::dialog_ui::tests::enter_control(
        app.channel_dialog_view().unwrap(),
        confirm_id(),
    );
    assert!(matches!(message, Message::ChannelUi(Action::ConfirmDelete)));
    drop(app.update(message));
    assert!(!app.channel_ui.modal_open());
    assert!(app.channel_ui.is_deleting(channel));
}

/// Deleting a non-empty channel is irreversible until Undo exists, so its
/// confirmation always asks and never offers "Don't ask again".
#[test]
fn deleting_a_channel_always_confirms_without_dont_ask_again() {
    let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
    assert_eq!(
        QUESTION.consequence(),
        crate::question::Consequence::Requested
    );
    assert_eq!(QUESTION.skippable(), None);

    drop(app.handle_channel_ui(Action::Delete(channel)));
    assert!(app.channel_ui.modal_open());
    assert!(!app.channel_ui.is_deleting(channel));
    let mut dialog = app
        .channel_dialog_view()
        .expect("delete channel confirmation dialog");
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let nodes = super::super::tests::accessible_nodes(
        &mut dialog,
        &renderer,
        iced::Size::new(900.0, 700.0),
    );
    assert!(
        !nodes
            .iter()
            .any(|node| node.node().label() == Some("Don't ask again")),
        "irreversible channel deletion must not offer Don't ask again"
    );

    drop(dialog);
    drop(app.update(Message::ChannelUi(Action::Dismiss)));
    assert!(!app.channel_ui.modal_open());
    assert!(!app.channel_ui.is_deleting(channel));
}

/// Deleting a channel with an earlier failure still shows that failure in its
/// confirmation dialog.
#[test]
fn deleting_a_failed_channel_shows_the_earlier_failure() {
    let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
    app.channel_ui.failed.insert(channel, "Disk full".into());
    drop(app.handle_channel_ui(Action::Delete(channel)));
    assert!(app.channel_ui.modal_open());
    assert!(!app.channel_ui.is_deleting(channel));
}

/// The channel changed under an answer: the same key pressed again must not
/// agree to what the question now says.
#[test]
fn a_changed_channel_is_asked_about_again_from_cancel() {
    let (mut app, channel, _survivor, _card) = channel_with_a_conversation();
    drop(app.handle_channel_ui(Action::Delete(channel)));
    let arrival = app.durable.cards[0].id;
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|current| current.id == channel)
        .unwrap()
        .cards
        .push(arrival);
    let again = app.update(Message::ChannelUi(Action::ConfirmDelete));
    assert!(!app.channel_ui.is_deleting(channel));
    assert_eq!(
        super::super::tests::focused_element(app.channel_dialog_view().unwrap(), again),
        Some(cancel_id())
    );
}

#[test]
fn cancel_or_escape_keeps_the_channel_and_cards() {
    for enter in [false, true] {
        let (mut app, channel, _survivor, card) = channel_with_a_conversation();
        let original = app.card_state(card).unwrap().clone();
        drop(app.handle_channel_ui(Action::Delete(channel)));
        let cancel = if enter {
            let message = super::super::dialog_ui::tests::enter_control(
                app.channel_dialog_view().unwrap(),
                cancel_id(),
            );
            assert!(matches!(message, Message::ChannelUi(Action::Dismiss)));
            message
        } else {
            Message::KeyEvent {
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
            }
        };
        drop(app.update(cancel));
        assert!(!app.channel_ui.modal_open());
        assert!(
            app.durable
                .channels
                .iter()
                .any(|current| current.id == channel)
        );
        assert_eq!(app.card_state(card), Some(&original));
        assert!(!app.channel_ui.deletion_running());
    }
}

#[test]
fn primary_channel_guard_and_selection_share_git_directory_fallback() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        "/repo/.git".into(),
        vec![],
        vec![],
    ));
    let channel = ProjectChannel {
        id: ChannelId::new(),
        project_id: project,
        title: String::new(),
        title_source: Default::default(),
        ordinal: 0,
        shared: false,
        cards: vec![],
        focused: None,
        checkout: None,
    };
    Arc::make_mut(&mut app.durable)
        .channels
        .push(channel.clone());
    let protected = app.project_primary_worktree(project).unwrap();
    drop(app.select_channel(channel.id));
    assert_eq!(protected, Path::new("/repo"));
    assert_eq!(app.active_workspace.as_deref(), Some(protected.as_path()));
}

#[test]
fn missing_daemon_is_not_close_proof_for_a_retained_native_card() {
    let no_daemon = |session: &crate::chat::Session, open_agents| {
        no_daemon_close_result(&[CardKind::Chat(session.clone())], open_agents)
    };
    let mut session = chat_session();
    assert!(no_daemon(&session, OpenAgents::Retire).is_ok());
    session.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
    assert!(no_daemon(&session, OpenAgents::Retire).is_err());
    // Its own close already confirmed that it stopped.
    assert!(no_daemon(&session, OpenAgents::RetireStopped).is_ok());
    session.launch.provider = crate::agent::Provider::Codex;
    session.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    assert!(no_daemon(&session, OpenAgents::Retire).is_err());
    let mut unnamed = chat_session();
    unnamed.launch.provider = crate::agent::Provider::Codex;
    unnamed.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
        socket: "/owned/control.sock".into(),
        allocator: crate::model::HostSessionProof {
            host_session_id: crate::model::HostSessionId::new("owner"),
            host_incarnation: crate::model::HostIncarnation::new("incarnation"),
            boot_id: "boot".into(),
        },
    });
    assert!(no_daemon(&unnamed, OpenAgents::Retire).is_err());
}

#[test]
fn deleting_a_channel_closes_paired_sources_once_and_skips_exited_terminals() {
    use crate::model::{TerminalContinuity, TerminalExit};
    let app = super::super::tests::context_inspector_test_app(true);
    let CardKind::Terminal(source) = &app.durable.cards[0].kind else {
        panic!("fixture must have a terminal");
    };
    let mut chat = chat_session();
    chat.launch.provider = crate::agent::Provider::Codex;
    chat.terminal = Some(Box::new(source.clone()));
    let cards = vec![
        CardKind::Chat(chat.clone()),
        CardKind::Terminal(source.clone()),
    ];
    let ids = channel_terminal_ids(&cards, &[chat.clone()]);
    assert_eq!(ids, HashSet::from([source.id]));
    assert!(channel_terminal_needs_close(source, &ids));
    // The retained pairing is still needed after the chat actor disappears.
    assert_eq!(channel_terminal_ids(&cards[..1], &[]), ids);
    // The current descriptor, not a stale saved pairing, owns the source.
    let mut live = chat;
    let paired = live.terminal.as_mut().unwrap();
    paired.id = crate::model::TerminalId::new();
    let current = paired.id;
    assert_eq!(
        channel_terminal_ids(&cards[..1], &[live]),
        HashSet::from([current])
    );
    let exit = TerminalExit {
        code: Some(0),
        signal: None,
        occurred_at_unix_ms: 0,
    };
    let mut ended = source.clone();
    ended.continuity = TerminalContinuity::Exited {
        last_exit: exit.clone(),
    };
    assert!(!channel_terminal_needs_close(&ended, &ids));
    ended.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: ended.launch.clone(),
        last_exit: Some(exit),
    };
    assert!(!channel_terminal_needs_close(&ended, &ids));
    assert!(!channel_terminal_needs_close(source, &HashSet::new()));
}

/// A channel is created to be used now, so the newest belongs at the top of
/// its project rather than at the bottom of a list that only grows.
#[test]
fn a_newly_created_channel_renders_above_the_ones_before_it() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));

    let _ = app.handle_channel_ui(Action::Create(project));
    let first = app.durable.active_channel.expect("the first channel opens");
    let _ = app.handle_channel_ui(Action::Create(project));
    let second = app
        .durable
        .active_channel
        .expect("the second channel opens");
    assert_ne!(first, second);

    app.refresh_sidebar_channels();
    let rows =
        crate::sidebar::channels_in_display_order(app.sidebar_model.projects[0].channels.iter());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, second, "the newest channel is the top row");
    assert_eq!(rows[1].id, first);
    let _ = app.handle_channel_ui(Action::Create(project));
    let third = app.durable.active_channel.unwrap();
    assert_ne!(third, second);
    assert_eq!(app.durable.channels.len(), 3);
    assert!(
        app.durable
            .channels
            .iter()
            .all(|channel| { channel.cards.len() == usize::from(channel.id == third) }),
        "only the active channel retains its unused default pane"
    );
    assert!(
        !app.modal_is_open(),
        "creating a channel opens its composer directly"
    );
}

#[test]
fn a_projection_that_changes_no_channel_row_keeps_the_sidebar_revision() {
    use crate::sidebar::SharedRevisioned;

    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let project = ProjectId::new();
    let id = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: project,
            title: "Parser".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    drop(app.project_workspace(false));
    let settled = SharedRevisioned::revision(&app.sidebar_model.projects);

    drop(app.project_workspace(false));
    app.refresh_sidebar_channels();
    assert_eq!(
        SharedRevisioned::revision(&app.sidebar_model.projects),
        settled,
        "rows that are already current take no new revision"
    );

    Arc::make_mut(&mut app.durable).channels[0].title = "Lexer".into();
    drop(app.project_workspace(false));
    assert_ne!(
        SharedRevisioned::revision(&app.sidebar_model.projects),
        settled,
        "a changed row takes a new revision"
    );
    assert_eq!(app.sidebar_model.projects[0].channels[0].title, "Lexer");

    Arc::make_mut(&mut app.durable).channels.clear();
    let renamed = SharedRevisioned::revision(&app.sidebar_model.projects);
    drop(app.project_workspace(false));
    assert_ne!(
        SharedRevisioned::revision(&app.sidebar_model.projects),
        renamed,
        "a removed row takes a new revision"
    );
    assert!(app.sidebar_model.projects[0].channels.is_empty());
}

#[test]
fn channel_uses_first_prompt_and_preserves_saved_names() {
    use crate::workspace_model::views::{Pane, Scope, View};

    let mut app = super::super::tests::context_inspector_test_app(false);
    let card = super::super::chat_ui::tests::live_chat_for_provider(
        &mut app,
        crate::agent::Provider::Omp,
        Some("first-provider-thread"),
    );
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("the chat that learns the first prompt");
    };
    let target = runtime.target;
    let project = ProjectId::new();
    let id = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards[0].title = "Native chat".into();
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id,
        project_id: project,
        title: String::new(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: Some(card),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));

    app.refresh_sidebar_channels();
    assert_eq!(
        app.sidebar_model.projects[0].channels[0].title,
        "New channel"
    );
    Arc::make_mut(&mut app.durable).cards[0].title = "Explain the parser".into();
    app.refresh_sidebar_channels();
    assert_eq!(
        app.sidebar_model.projects[0].channels[0].title,
        "New channel"
    );

    // The live chat can learn its first thread before the shared pane
    // publishes the same ID. Its attached actor still owns the title.
    let mut pane = Pane::from_card(app.card_state(card).unwrap(), Some("/repo".into())).unwrap();
    let CardKind::Chat(canonical) = &mut pane.kind else {
        panic!("the registry holds the chat");
    };
    assert!(canonical.proof.is_some());
    canonical.launch.session_id = None;
    app.workspace_model.views.push(View {
        scope: Scope::Channel(id),
        revision: 1,
        panes: vec![pane],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
    let prompt = format!("Explain the parser {}", "with detailed context ".repeat(12));
    let expected = crate::workspace_model::request_title(&prompt).expect("prompt has a title");
    app.name_channel_from_prompt(target, &prompt, false);
    assert_eq!(app.durable.channels[0].title, expected);
    assert_eq!(app.sidebar_model.projects[0].channels[0].title, expected);

    let durable = Arc::make_mut(&mut app.durable);
    durable.cards[0].title = "A later conversation title".into();
    app.name_channel_from_prompt(target, "A later prompt must not replace it", false);
    app.refresh_sidebar_channels();
    assert_eq!(app.sidebar_model.projects[0].channels[0].title, expected);
    assert_eq!(app.durable.channels[0].title, expected);
}

#[test]
fn channel_title_consumer_requires_primary_chat_and_current_view_despite_local_order() {
    use crate::model::ChannelTitleSource;
    use crate::workspace_model::views::{Pane, Scope, View};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let utility = app.durable.cards[0].id;
    let mut a = app.durable.cards[0].clone();
    a.id = CardId::new();
    a.kind = CardKind::Chat(chat_session());
    let mut b = a.clone();
    b.id = CardId::new();
    b.kind = CardKind::Chat(chat_session());
    let id = ChannelId::new();
    let project = ProjectId::new();
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.extend([a.clone(), b.clone()]);
    durable.channels.push(ProjectChannel {
        id,
        project_id: project,
        title: String::new(),
        title_source: ChannelTitleSource::Prompt,
        ordinal: 0,
        shared: true,
        cards: vec![utility, a.id, b.id],
        focused: Some(a.id),
        checkout: None,
    });
    app.workspace_model.views.push(View {
        scope: Scope::Channel(id),
        revision: 1,
        panes: vec![
            Pane::from_card(&a, Some("/repo".into())).unwrap(),
            Pane::from_card(&b, Some("/repo".into())).unwrap(),
        ],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
    assert_eq!(
        app.channel_primary_chat(&app.durable.channels[0]),
        Some(a.id)
    );
    assert!(!app.suggest_channel_title(
        b.id,
        "Sibling conversation".into(),
        ChannelTitleSource::Provider
    ));
    assert!(app.suggest_channel_title(
        a.id,
        "Encryption review".into(),
        ChannelTitleSource::Provider
    ));
    assert!(app.suggest_channel_title(
        a.id,
        "Encryption and throughput review".into(),
        ChannelTitleSource::Provider
    ));
    assert!(!app.suggest_channel_title(
        a.id,
        "Encryption and throughput review".into(),
        ChannelTitleSource::Provider
    ));
    // A watcher can update the authoritative view before the local cards
    // are projected. Local stale primary membership alone grants nothing.
    app.workspace_model.views[0].panes.swap(0, 1);
    app.workspace_model.views[0].revision += 1;
    assert!(!app.suggest_channel_title(
        a.id,
        "Delayed old owner".into(),
        ChannelTitleSource::Provider
    ));
    let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
    channel.cards = vec![utility, b.id, a.id];
    channel.title.clear();
    channel.title_source = ChannelTitleSource::Prompt;
    assert!(app.suggest_channel_title(
        b.id,
        "Review the next task".into(),
        ChannelTitleSource::Prompt
    ));
    let channel = &mut Arc::make_mut(&mut app.durable).channels[0];
    channel.title = "My project name".into();
    channel.title_source = ChannelTitleSource::Manual;
    assert!(!app.suggest_channel_title(
        b.id,
        "Late generated name".into(),
        ChannelTitleSource::Provider
    ));
    assert_eq!(app.durable.channels[0].title, "My project name");
}

/// Channel rows are rebuilt on every structural update, so the refresh
/// must stay linear: many projects, channels and cards produce exactly the
/// rows a per-project scan would, in durable order.
#[test]
fn sidebar_channel_rows_at_scale_follow_durable_order_per_project() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let template = app.durable.cards[0].clone();
    let projects = (0..8).map(|_| ProjectId::new()).collect::<Vec<_>>();
    for (index, project) in projects.iter().enumerate() {
        app.sidebar_model.projects.push(SidebarProject::new(
            *project,
            RepositoryId::new(),
            format!("project {index}"),
            format!("/repo-{index}").into(),
            Vec::new(),
            Vec::new(),
        ));
    }
    let durable = Arc::make_mut(&mut app.durable);
    // Interleave projects so grouping cannot rely on adjacency.
    for ordinal in 0..200 {
        let cards = (0..3)
            .map(|_| {
                let mut card = template.clone();
                card.id = CardId::new();
                durable.cards.push(card.clone());
                card.id
            })
            .collect::<Vec<_>>();
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: projects[ordinal % projects.len()],
            title: format!("channel {ordinal}"),
            ordinal: ordinal as u32,
            shared: false,
            focused: cards.first().copied(),
            cards,
            checkout: None,
        });
    }
    let live = app.durable.channels[7].id;
    app.channel_ui.failed.insert(live, "kept".into());
    app.channel_ui
        .failed
        .insert(ChannelId::new(), "gone".into());

    app.refresh_sidebar_channels();
    for project in &app.sidebar_model.projects {
        let expected = app
            .durable
            .channels
            .iter()
            .filter(|channel| channel.project_id == project.id)
            .map(|channel| (channel.id, channel.title.as_str()))
            .collect::<Vec<_>>();
        let rows = project
            .channels
            .iter()
            .map(|row| (row.id, row.title.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(rows, expected);
        assert!(project.channels.iter().all(|row| row.has_panes));
    }
    assert_eq!(
        app.channel_ui.failed.keys().copied().collect::<Vec<_>>(),
        [live],
        "only live channels keep a failure"
    );

    // A removed channel leaves its project's rows on the next refresh.
    let removed = Arc::make_mut(&mut app.durable).channels.remove(0);
    app.refresh_sidebar_channels();
    let rows = &app.sidebar_model.projects[0].channels;
    assert!(rows.iter().all(|row| row.id != removed.id));
    assert_eq!(rows.len(), 200 / projects.len() - 1);
}

/// The chrome pass resolves channel titles in one sweep; it must present a
/// chat exactly as the single-card lookup does.
#[test]
fn chat_chrome_takes_its_channel_title_like_the_single_card_lookup() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let card = app.workspace.focused().unwrap();
    let other = ChannelId::new();
    let named = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let session = chat_session();
    durable.cards[0].title = session.launch.provider.chat_title().into();
    durable.cards[0].kind = crate::model::CardKind::Chat(session);
    let project = ProjectId::new();
    // An untitled channel first: the first *titled* channel names the chat.
    for (id, title) in [(other, ""), (named, "Parser rewrite")] {
        durable.channels.push(ProjectChannel {
            title_source: crate::model::ChannelTitleSource::Manual,
            id,
            project_id: project,
            title: title.into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    }
    drop(app.sync_chrome());
    let state = app.card_state(card).unwrap();
    assert_eq!(app.card_display_title(state), "Parser rewrite");
    assert_eq!(app.repository_chrome(state), "Parser rewrite");
    assert_eq!(app.card_chrome[&card].title, "Parser rewrite");

    Arc::make_mut(&mut app.durable).channels[1].title = "Renamed".into();
    drop(app.sync_chrome());
    assert_eq!(app.card_chrome[&card].title, "Renamed");
}

fn chat_session() -> crate::chat::Session {
    chat_session_of(crate::agent::Provider::Omp)
}

fn chat_session_of(provider: crate::agent::Provider) -> crate::chat::Session {
    crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: crate::model::TerminalId::new(),
        launch: crate::chat::Launch {
            provider,
            recipe: crate::model::LaunchRecipe {
                unset_environment: Default::default(),
                program: "/bin/sh".into(),
                arguments: Vec::new(),
                working_directory: std::path::PathBuf::from("/tmp"),
                environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
    }
}

/// A channel contains chats rather than being one, so its row reports how
/// many it holds. Only open chat cards count: a terminal that happens to
/// live in the channel is not a conversation, and a closing card is no
/// longer there. The channel's own identity is unaffected by either, which
/// is what keeps a channel-level action distinct from the chats inside it.
#[test]
fn a_channel_row_counts_only_the_open_chats_it_contains() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let id = ChannelId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let terminal = durable.cards[0].id;
    let first = CardId::new();
    let second = CardId::new();
    let mut chat = durable.cards[0].clone();
    chat.kind = crate::model::CardKind::Chat(chat_session());
    chat.id = first;
    chat.title = "Explain the parser".into();
    durable.cards.push(chat.clone());
    chat.id = second;
    chat.kind = crate::model::CardKind::Chat(chat_session());
    chat.title = "Draft the migration".into();
    durable.cards.push(chat);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id,
        project_id: project,
        title: "Investigation".into(),
        ordinal: 0,
        shared: false,
        cards: vec![terminal, first, second],
        focused: Some(first),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));

    app.refresh_sidebar_channels();
    assert_eq!(app.sidebar_model.projects[0].channels[0].chats, 2);
    assert_eq!(app.sidebar_model.projects[0].channels[0].id, id);

    let durable = Arc::make_mut(&mut app.durable);
    durable
        .cards
        .iter_mut()
        .find(|card| card.id == second)
        .unwrap()
        .existence = Existence::Closing {
        operation_id: crate::model::OperationId::new(),
    };
    app.refresh_sidebar_channels();
    assert_eq!(app.sidebar_model.projects[0].channels[0].chats, 1);
    assert_eq!(app.sidebar_model.projects[0].channels[0].id, id);
}

/// Any open card makes a channel somewhere the user has work, a plain
/// shell included, even though only conversations count as its chats.
/// Once the last one closes the row has nothing open and mutes.
#[test]
fn a_channel_row_holds_panes_while_any_card_in_it_is_open() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let shell = app.durable.cards[0].id;
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: vec![shell],
            focused: Some(shell),
            checkout: None,
        });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));

    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(row.chats, 0, "a shell is not a chat");
    assert!(row.has_panes, "but it is an open pane");

    Arc::make_mut(&mut app.durable).cards[0].existence =
        super::super::project_ui::removed_existence("closed");
    app.refresh_sidebar_channels();
    assert!(!app.sidebar_model.projects[0].channels[0].has_panes);
}

/// The Work board names an untitled agent by the channel it is open in,
/// as the sidebar names that channel, and follows a rename and a close.
#[test]
fn the_work_board_learns_which_channel_each_session_is_open_in() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let shell = app.durable.cards[0].id;
    let session = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();
    let channel = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: project,
            title: "Investigation".into(),
            ordinal: 0,
            shared: false,
            cards: vec![shell],
            focused: Some(shell),
            checkout: None,
        });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    let place = |app: &super::super::Cagents| {
        app.work_ui
            .place_of(session)
            .map(|place| (place.channel.clone(), place.position))
    };

    app.refresh_sidebar_channels();
    assert_eq!(place(&app), Some(("Investigation".into(), 0)));
    Arc::make_mut(&mut app.durable).channels[0].title = "Login fix".into();
    app.refresh_sidebar_channels();
    assert_eq!(place(&app), Some(("Login fix".into(), 0)));
    Arc::make_mut(&mut app.durable).cards[0].existence =
        super::super::project_ui::removed_existence("closed");
    app.refresh_sidebar_channels();
    assert_eq!(place(&app), None);
}

/// The row counts who is at work in the channel: each live agent by its
/// provider, the leftmost agent's kind first and the rest working first,
/// then each open shell. A chat
/// whose provider has not started shows nothing, and an ended shell drops
/// out, as does an agent whose activity ends.
#[test]
fn a_channel_row_shows_its_live_agents_then_its_shells() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let shell = durable.cards[0].id;
    let [idle, working, unstarted] = [CardId::new(), CardId::new(), CardId::new()];
    for (id, provider) in [
        (idle, Provider::Codex),
        (working, Provider::Claude),
        (unstarted, Provider::Claude),
    ] {
        let mut chat = durable.cards[0].clone();
        chat.kind = crate::model::CardKind::Chat(chat_session_of(provider));
        chat.id = id;
        durable.cards.push(chat);
    }
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project,
        title: "Investigation".into(),
        ordinal: 0,
        shared: false,
        cards: vec![shell, idle, working, unstarted],
        focused: Some(idle),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    app.sidebar_state
        .set_card_activity(idle, Activity::new(Provider::Codex, ActivityState::Idle));
    app.sidebar_state.set_card_activity(
        working,
        Activity::new(Provider::Claude, ActivityState::Working),
    );
    // What a native chat reports before its provider starts and after it
    // exits.
    app.sidebar_state.set_card_activity(
        unstarted,
        Activity::new(Provider::Claude, ActivityState::Unknown),
    );

    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(
        row.members.description(),
        "Codex, idle; Claude Code, working; Terminal"
    );
    assert!(
        row.tooltip_for_test()
            .contains("Codex, idle; Claude Code, working; Terminal")
    );
    assert!(
        row.accessible_name_for_test()
            .contains("Codex, idle; Claude Code, working; Terminal")
    );
    // The members say who is working; the attention line doesn't again.
    assert_eq!(row.attention.working, 1);
    assert!(
        !row.tooltip_for_test().contains("1 agent working"),
        "{}",
        row.tooltip_for_test()
    );
    assert!(!row.accessible_name_for_test().contains("1 agent working"));

    let durable = Arc::make_mut(&mut app.durable);
    let crate::model::CardKind::Terminal(session) = &mut durable.cards[0].kind else {
        panic!("the fixture's first card is a shell");
    };
    // A shell whose runtime failed has nobody in it.
    session.continuity = crate::model::TerminalContinuity::Failed {
        typed_error: crate::model::RuntimeError {
            code: "spawn".into(),
            message: "fixture".into(),
        },
        retryable: true,
    };
    app.refresh_sidebar_channels();
    assert_eq!(
        app.sidebar_model.projects[0].channels[0]
            .members
            .description(),
        "Codex, idle; Claude Code, working"
    );

    let durable = Arc::make_mut(&mut app.durable);
    let crate::model::CardKind::Terminal(session) = &mut durable.cards[0].kind else {
        panic!("the fixture's first card is a shell");
    };
    session.continuity = crate::model::TerminalContinuity::Exited {
        last_exit: super::super::terminal_exit(0, None),
    };
    app.sidebar_state.clear_agent_activity(working);
    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(row.members.description(), "Codex, idle");

    app.sidebar_state.clear_agent_activity(idle);
    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert!(row.members.is_empty(), "the channel keeps its glyph");
}

/// The row's mark is the leftmost agent pane, whatever the others are
/// doing: it is the pane the user reads the channel by in its strip. A
/// plain shell before it does not lead, and moving another agent's pane
/// to the left hands it the mark. The badge still counts everyone and
/// the row's end still says who is working.
#[test]
fn a_channel_row_is_led_by_its_leftmost_agent_pane() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::sidebar::{ChannelMember, Standing};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let shell = durable.cards[0].id;
    let [terminal_agent, chat] = [CardId::new(), CardId::new()];
    let mut agent_terminal = durable.cards[0].clone();
    agent_terminal.id = terminal_agent;
    durable.cards.push(agent_terminal);
    let mut claude = durable.cards[0].clone();
    claude.kind = crate::model::CardKind::Chat(chat_session_of(Provider::Claude));
    claude.id = chat;
    durable.cards.push(claude);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project,
        title: "halfcheetah".into(),
        ordinal: 0,
        shared: false,
        cards: vec![shell, terminal_agent, chat],
        focused: Some(chat),
        checkout: None,
    });
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    app.sidebar_state.set_card_activity(
        terminal_agent,
        Activity::new(Provider::Antigravity, ActivityState::Idle),
    );
    app.sidebar_state.set_card_activity(
        chat,
        Activity::new(Provider::Claude, ActivityState::Working),
    );

    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(
        row.members.lead(),
        Some(ChannelMember::Agent(Provider::Antigravity, Standing::Idle)),
        "the leftmost agent leads though another works and a shell is further left"
    );
    assert_eq!(row.members.len(), 3, "the badge counts every member");
    assert_eq!(row.attention.working, 1, "the row's end says who works");

    // Dragging the chat's tab to the front hands it the mark.
    Arc::make_mut(&mut app.durable).channels[0].cards = vec![chat, shell, terminal_agent];
    app.refresh_sidebar_channels();
    assert_eq!(
        app.sidebar_model.projects[0].channels[0].members.lead(),
        Some(ChannelMember::Agent(Provider::Claude, Standing::Working))
    );

    // With no agent left, the shell is all there is to show.
    app.sidebar_state.clear_agent_activity(chat);
    app.sidebar_state.clear_agent_activity(terminal_agent);
    Arc::make_mut(&mut app.durable).channels[0].cards = vec![chat, shell];
    app.refresh_sidebar_channels();
    assert_eq!(
        app.sidebar_model.projects[0].channels[0].members.lead(),
        Some(ChannelMember::Terminal)
    );

    // The channel on screen is read in its strip's order, which runs
    // ahead of its saved cards: a pane put at the front of the strip
    // leads before the next save moves it there in the saved list.
    for (card, provider, state) in [
        (terminal_agent, Provider::Antigravity, ActivityState::Idle),
        (chat, Provider::Claude, ActivityState::Working),
    ] {
        app.sidebar_state
            .set_card_activity(card, Activity::new(provider, state));
    }
    let durable = Arc::make_mut(&mut app.durable);
    durable.channels[0].cards = vec![shell, terminal_agent, chat];
    durable.active_channel = Some(durable.channels[0].id);
    app.workspace
        .add_card(
            WorkspaceCard::new(chat, "halfcheetah", CardWidth::Fraction(0.5)).unwrap(),
            0,
            false,
        )
        .unwrap();
    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(
        row.members.lead(),
        Some(ChannelMember::Agent(Provider::Claude, Standing::Working))
    );
    assert!(
        row.members
            .description()
            .starts_with("Claude Code, working"),
        "the tooltip opens with the member the mark shows: {}",
        row.members.description()
    );
}

/// The tooltip lists the members its badge counts, followed by the
/// remaining chats (#3593). An idle agent and a shell both count as
/// members. A channel with no members shows its chat count.
#[test]
fn a_channel_rows_tooltip_names_whom_its_badge_counts() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let shell = durable.cards[0].id;
    let [claude, codex, ended] = [CardId::new(), CardId::new(), CardId::new()];
    for (id, provider) in [
        (claude, Provider::Claude),
        (codex, Provider::Codex),
        (ended, Provider::Claude),
    ] {
        let mut chat = durable.cards[0].clone();
        chat.kind = crate::model::CardKind::Chat(chat_session_of(provider));
        chat.id = id;
        durable.cards.push(chat);
    }
    let channel = |cards: Vec<CardId>| ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project,
        title: "Investigation".into(),
        ordinal: 0,
        shared: false,
        focused: cards.first().copied(),
        cards,
        checkout: None,
    };
    durable.channels.push(channel(vec![claude, codex, ended]));
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    for (card, provider, state) in [
        (claude, Provider::Claude, ActivityState::Idle),
        (codex, Provider::Codex, ActivityState::Idle),
        // A native chat may report this during startup or reconnection.
        (ended, Provider::Claude, ActivityState::Unknown),
    ] {
        app.sidebar_state
            .set_card_activity(card, Activity::new(provider, state));
    }

    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(row.members.len(), 2);
    assert_eq!(
        row.tooltip_for_test(),
        "Investigation\nClaude Code, idle; Codex, idle; 1 other chat"
    );
    assert!(
        row.accessible_name_for_test().starts_with(
            "Open channel Investigation, Claude Code, idle; Codex, idle; 1 other chat"
        ),
        "{}",
        row.accessible_name_for_test()
    );

    Arc::make_mut(&mut app.durable).channels[0] = channel(vec![claude, shell]);
    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert_eq!(row.members.len(), 2);
    assert_eq!(
        row.tooltip_for_test(),
        "Investigation\nClaude Code, idle; Terminal"
    );
    assert_eq!(
        row.accessible_name_for_test(),
        "Open channel Investigation, Claude Code, idle; Terminal"
    );

    // Nobody in it: the chat count.
    app.sidebar_state.clear_agent_activity(claude);
    app.sidebar_state.clear_agent_activity(codex);
    Arc::make_mut(&mut app.durable).channels[0] = channel(vec![claude, codex, ended]);
    app.refresh_sidebar_channels();
    let row = &app.sidebar_model.projects[0].channels[0];
    assert!(row.members.is_empty());
    assert_eq!(row.tooltip_for_test(), "Investigation · 3 chats");
}

#[test]
fn empty_channels_delete_without_confirmation_even_with_closed_cards() {
    for closed_card in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let id = ChannelId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let cards = if closed_card {
            let mut card = durable.cards[0].clone();
            card.id = CardId::new();
            card.kind = CardKind::Chat(chat_session());
            card.existence = super::super::project_ui::removed_existence("closed fixture");
            let ids = vec![card.id];
            durable.cards.push(card);
            ids
        } else {
            Vec::new()
        };
        durable.channels.push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: ProjectId::new(),
            title: "Empty".into(),
            ordinal: 0,
            shared: false,
            cards,
            focused: None,
            checkout: None,
        });
        let _ = app.handle_channel_ui(Action::Delete(id));
        assert!(!app.durable.channels.iter().any(|channel| channel.id == id));
        assert!(!app.channel_ui.modal_open());
    }
}

#[test]
fn a_channel_with_a_cli_terminal_still_requires_confirmation() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let id = ChannelId::new();
    let card = app.durable.cards[0].id;
    assert!(matches!(app.durable.cards[0].kind, CardKind::Terminal(_)));
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id,
            project_id: ProjectId::new(),
            title: "CLI".into(),
            ordinal: 0,
            shared: false,
            cards: vec![card],
            focused: Some(card),
            checkout: None,
        });
    let _ = app.handle_channel_ui(Action::Delete(id));
    assert_eq!(
        app.channel_ui
            .dialog
            .as_ref()
            .unwrap()
            .consent
            .conversations,
        1
    );
    assert!(app.durable.channels.iter().any(|channel| channel.id == id));
}

/// `channel_with_a_conversation`, plus an editor pane in the doomed
/// channel holding `runtime`'s work.
fn channel_with_an_editor(
    runtime: impl FnOnce(CardId) -> crate::repository_widget::RepositoryRuntime,
) -> (Cagents, ChannelId, CardId, CardId) {
    let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
    let editor = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut state = durable.cards[0].clone();
    state.id = editor;
    state.title = "project".into();
    state.kind = CardKind::Repository(crate::model::RepositoryView {
        project: durable.channels[0].project_id,
        repository: "/repo/.git".into(),
        worktree: "/repo".into(),
        selected_file: None,
        reveal: None,
    });
    durable.cards.push(state);
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == doomed)
        .unwrap()
        .cards
        .push(editor);
    app.cards
        .insert(editor, CardRuntime::Repository(Box::new(runtime(editor))));
    (app, doomed, conversation, editor)
}

fn channel_exists(app: &Cagents, id: ChannelId) -> bool {
    app.durable.channels.iter().any(|channel| channel.id == id)
}

/// Both confirmations say which agents a deletion stops, as of now.
#[test]
fn a_channel_deletion_names_the_agents_it_stops() {
    use crate::agent::{Activity, ActivityState, Provider};
    let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
    drop(app.handle_channel_ui(Action::Delete(doomed)));
    super::super::sidebar_selection_ui::tests::select(&mut app, &[doomed, survivor]);
    drop(app.begin_sidebar_group_delete());
    let card = app.card_state(conversation).unwrap();
    // The confirmation names it as its pane is named.
    let warning = format!(
        "1 agent is still working and will be stopped: {}.",
        app.card_display_title(card)
    );
    for (state, stopped) in [
        (ActivityState::Working, true),
        (ActivityState::Approval, true),
        (ActivityState::Question, true),
        (ActivityState::Background, true),
        (ActivityState::LeftRunning, false),
        (ActivityState::Idle, false),
        (ActivityState::Unknown, false),
    ] {
        app.sidebar_state
            .set_card_activity(conversation, Activity::new(Provider::Claude, state));
        for (dialog, mut view) in [
            ("one", app.channel_dialog_view().unwrap()),
            ("several", app.sidebar_selection_dialog().unwrap()),
        ] {
            let texts = super::super::chat_ui::test_support::texts(
                &mut view,
                iced::Size::new(1200.0, 900.0),
            );
            assert_eq!(texts.contains(&warning), stopped, "{dialog}: {texts:?}");
        }
    }
}

/// Deleting a channel never silently takes an editor's unsaved or
/// in-flight work with it: every route asks first or refuses, and the
/// confirmation names the file and offers Save before anything closes.
#[test]
fn unsaved_or_saving_editors_block_silent_channel_deletion() {
    use crate::repository_widget::RepositoryRuntime;
    for runtime in [
        RepositoryRuntime::dirty_fixture as fn(CardId) -> RepositoryRuntime,
        |card| RepositoryRuntime::post_persist_failure_fixture(card).0,
    ] {
        // With no conversation left in it, the pointer Delete used to
        // delete the channel at once.
        let (mut app, doomed, conversation, editor) = channel_with_an_editor(runtime);
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .retain(|card| *card != conversation);
        drop(app.handle_channel_ui(Action::Delete(doomed)));
        let dialog = app.channel_ui.dialog.as_ref().expect("deletion asks first");
        assert_eq!(dialog.consent.conversations, 0);
        assert_eq!(dialog.consent.unsaved, vec![(editor, "notes.txt".into())]);
        assert_eq!(
            unsaved_editors_notice(&dialog.consent.unsaved, 1).as_deref(),
            Some(
                "\"notes.txt\" has unsaved changes. You can save or discard them before the channel is deleted."
            )
        );

        // Confirming hands the editor to its own Save / Discard / Cancel
        // question; the channel and the editor are both still there.
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        assert!(channel_exists(&app, doomed));
        assert!(
            app.dialogs
                .dirty_repository_close
                .as_ref()
                .is_some_and(|close| {
                    close.card == editor && close.intent == DirtyCloseIntent::Channel(doomed)
                })
        );
        assert!(app.editor_holds_unsaved_work(editor));

        // Routes with no dialog of their own, such as a group deletion or
        // a retry, refuse rather than discard the editor.
        drop(app.delete_channel(doomed));
        assert!(channel_exists(&app, doomed) && !app.channel_ui.is_deleting(doomed));
        assert!(app.editor_holds_unsaved_work(editor));
        let deadline = Instant::now() + CHANNEL_DELETE_START_TIMEOUT;
        app.channel_ui.deleting.insert(
            doomed,
            PendingDeletion {
                deadline,
                requested_here: true,
                asked: false,
                given_up: 0,
                kept_here: Vec::new(),
                accepted: None,
            },
        );
        drop(app.handle_channel_ui(Action::RetryDelete(doomed, deadline)));
        assert!(channel_exists(&app, doomed) && app.editor_holds_unsaved_work(editor));
        assert!(
            app.channel_ui.failed.contains_key(&doomed),
            "a deletion already under way reports the refusal on its row"
        );
    }
}

/// A channel's sessions close on its own device: one that is away
/// refuses the deletion with why, and nothing goes to the primary.
#[test]
fn a_channel_on_a_device_that_is_away_closes_nothing_on_the_primary() {
    use crate::app::device_keys::{away, place_card_on};
    use cosmic::iced::futures::StreamExt;
    let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
    place_card_on(&mut app, conversation, away());
    assert_eq!(app.channel_device(doomed), away());
    let task = app.close_deleted_channel_sessions(doomed);
    let mut results = Vec::new();
    super::super::tests::current_thread_runtime().block_on(async {
        let mut stream = iced::runtime::task::into_stream(task).expect("the close runs");
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(Message::ChannelUi(
                Action::SessionsClosed(id, _, result),
            ))) = action
            {
                results.push((id, result));
            }
        }
    });
    assert_eq!(
        results,
        [(
            doomed,
            Err(crate::device::DeviceUnavailable(away()).to_string())
        )]
    );
}

/// An editor that picks up unsaved work while the channel's sessions
/// close stops the deletion at its completion.
#[test]
fn unsaved_work_arriving_while_sessions_close_fails_the_deletion() {
    use crate::repository_widget::RepositoryRuntime;
    let (mut app, doomed, _conversation, editor) = channel_with_an_editor(|card| {
        RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
    });
    assert!(!app.editor_holds_unsaved_work(editor));
    drop(app.handle_channel_ui(Action::Delete(doomed)));
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(app.channel_ui.is_deleting(doomed));

    app.cards.insert(
        editor,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor))),
    );
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Ok(()),
    )));
    assert!(channel_exists(&app, doomed));
    assert!(app.channel_ui.failed.contains_key(&doomed));
    assert!(app.editor_holds_unsaved_work(editor));
}

/// Lists the open panes of `channel` in the registry's view, as sharing them
/// does.
fn share_panes(app: &mut Cagents, channel: ChannelId) {
    use crate::workspace_model::views::{Pane, Scope, View};
    let row = app
        .durable
        .channels
        .iter()
        .find(|row| row.id == channel)
        .unwrap();
    let panes = row
        .cards
        .iter()
        .filter_map(|card| Pane::from_card(app.card_state(*card)?, Some("/repo".into())))
        .collect();
    app.workspace_model.views.push(View {
        scope: Scope::Channel(channel),
        revision: 1,
        panes,
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
}

/// The registry lists a pane without what belongs to one window: which
/// project a file is of there, and where a page is scrolled.
#[test]
fn deleting_a_channel_takes_its_open_file_and_scrolled_page() {
    use crate::repository_widget::RepositoryRuntime;
    for page in [false, true] {
        let (mut app, doomed, conversation, pane) = channel_with_an_editor(|card| {
            RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
        });
        if page {
            app.cards.remove(&pane);
            app.card_state_mut(pane).unwrap().kind = scrolled_page();
        }
        share_panes(&mut app, doomed);
        drop(app.delete_channel(doomed));
        let operation = app.channel_ui.close_operation(doomed);
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        assert!(
            app.channel_ui.failed.is_empty(),
            "page: {page}, {:?}",
            app.channel_ui.failed
        );
        assert!(!channel_exists(&app, doomed));
        for card in [conversation, pane] {
            assert!(!app.card_state(card).unwrap().existence.is_open());
        }
    }
}

fn scrolled_page() -> CardKind {
    let url = url::Url::parse("https://example.com/").unwrap();
    CardKind::Browser(crate::model::BrowserSession {
        id: crate::model::BrowserId::new(),
        current_url: url.clone(),
        history: vec![url],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 240.0,
        fidelity: crate::model::BrowserRestoreFidelity::HistoryAndScroll,
    })
}

/// A page that goes on loading, a terminal that says what it would resume, a
/// new title and Settings opened elsewhere are not new work in the channel.
/// Another page in the pane's place is.
#[test]
fn ordinary_changes_while_sessions_close_do_not_refuse_a_channel_deletion() {
    for changed in ["page", "resume hint", "title", "settings", "another page"] {
        let (mut app, doomed, conversation, pane) =
            channel_with_an_editor(crate::repository_widget::RepositoryRuntime::dirty_fixture);
        app.cards.remove(&pane);
        app.card_state_mut(pane).unwrap().kind = scrolled_page();
        app.card_state_mut(conversation).unwrap().kind =
            super::super::tests::terminal_card_state().kind;
        let settings = CardId::new();
        let durable = Arc::make_mut(&mut app.durable);
        let mut visiting = durable.cards[0].clone();
        visiting.id = settings;
        visiting.kind = CardKind::Settings;
        durable.cards.push(visiting);
        let cards = &mut durable
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards;
        cards.push(settings);
        app.cards.insert(settings, CardRuntime::Settings);
        share_panes(&mut app, doomed);

        drop(app.delete_channel(doomed));
        let operation = app.channel_ui.close_operation(doomed);
        match changed {
            "page" => {
                let CardKind::Browser(page) = &mut app.card_state_mut(pane).unwrap().kind else {
                    unreachable!()
                };
                page.current_url = url::Url::parse("https://example.com/next").unwrap();
                page.scroll_y = 0.0;
            }
            "resume hint" => {
                let CardKind::Terminal(session) =
                    &mut app.card_state_mut(conversation).unwrap().kind
                else {
                    unreachable!()
                };
                session.resume_hint = Some("claude --resume fixture".into());
            }
            "title" => app.card_state_mut(conversation).unwrap().title = "Renamed".into(),
            "settings" => Arc::make_mut(&mut app.durable)
                .channels
                .iter_mut()
                .for_each(|channel| channel.cards.retain(|card| *card != settings)),
            "another page" => app.card_state_mut(pane).unwrap().kind = scrolled_page(),
            _ => unreachable!(),
        }
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
        let refused = changed == "another page";
        assert_eq!(channel_exists(&app, doomed), refused, "{changed}");
        assert_eq!(
            app.channel_ui.failed.contains_key(&doomed),
            refused,
            "{changed}"
        );
        assert_eq!(
            app.card_state(pane).unwrap().existence.is_open(),
            refused,
            "{changed}"
        );
        assert!(
            app.card_state(settings).unwrap().existence.is_open(),
            "{changed}"
        );
    }
}

/// A pane the registry lists in another channel could not go with this one, so
/// the deletion is refused while its chat still runs.
#[test]
fn a_channel_that_could_not_be_deleted_keeps_its_chat_running() {
    use crate::workspace_model::views::Scope;
    let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
    share_panes(&mut app, doomed);
    app.workspace_model.views[0].scope = Scope::Channel(survivor);
    drop(app.delete_channel(doomed));
    assert!(!app.channel_ui.closing_sessions(doomed), "nothing stops");
    assert!(!app.channel_ui.is_deleting(doomed));
    assert!(app.channel_ui.failed.contains_key(&doomed));
    assert_eq!(app.durable.active_channel, Some(doomed));
    assert!(app.card_state(conversation).unwrap().existence.is_open());

    app.workspace_model.views[0].scope = Scope::Channel(doomed);
    drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
    assert!(app.channel_ui.closing_sessions(doomed));
}

/// Each named editor is asked in turn; cancelling any of them keeps the
/// channel, even after another was discarded.
#[test]
fn every_unsaved_editor_is_resolved_before_the_channel_goes() {
    use crate::repository_widget::RepositoryRuntime;
    let (mut app, doomed, _conversation, first) =
        channel_with_an_editor(RepositoryRuntime::dirty_fixture);
    let second = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut state = durable
        .cards
        .iter()
        .find(|card| card.id == first)
        .unwrap()
        .clone();
    state.id = second;
    durable.cards.push(state);
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == doomed)
        .unwrap()
        .cards
        .push(second);
    app.cards.insert(
        second,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(second))),
    );

    drop(app.handle_channel_ui(Action::Delete(doomed)));
    assert_eq!(
        app.channel_ui
            .dialog
            .as_ref()
            .unwrap()
            .consent
            .unsaved
            .len(),
        2
    );
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(
        app.dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == first)
    );
    drop(app.update(Message::DiscardAndCloseRepository(first)));
    assert!(
        app.dialogs
            .dirty_repository_close
            .as_ref()
            .is_some_and(|close| close.card == second)
    );
    assert!(!app.channel_ui.is_deleting(doomed));
    drop(app.update(Message::CancelRepositoryClose));
    assert!(app.channel_ui.resolving.is_none());
    assert!(channel_exists(&app, doomed) && !app.channel_ui.is_deleting(doomed));
    assert!(app.editor_holds_unsaved_work(second));
}

#[test]
fn discarding_the_named_editor_completes_the_confirmed_deletion_and_cancel_keeps_it() {
    use crate::repository_widget::RepositoryRuntime;
    for discard in [true, false] {
        let (mut app, doomed, _conversation, editor) =
            channel_with_an_editor(RepositoryRuntime::dirty_fixture);
        drop(app.handle_channel_ui(Action::Delete(doomed)));
        drop(app.handle_channel_ui(Action::ConfirmDelete));
        if discard {
            drop(app.update(Message::DiscardAndCloseRepository(editor)));
            assert!(app.dialogs.dirty_repository_close.is_none());
            assert!(
                app.channel_ui.is_deleting(doomed),
                "the deletion the user confirmed goes ahead"
            );
        } else {
            drop(app.update(Message::CancelRepositoryClose));
            assert!(app.channel_ui.resolving.is_none());
            assert!(!app.channel_ui.is_deleting(doomed));
            assert!(channel_exists(&app, doomed) && app.editor_holds_unsaved_work(editor));
        }
    }
}

/// The confirmation's account of the channel is fixed when it opens. A
/// pane that arrives or changes source meanwhile is not deleted on the
/// strength of a dialog that never showed it.
#[test]
fn deletion_consent_is_fixed_when_the_confirmation_opens() {
    let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
    drop(app.handle_channel_ui(Action::Delete(doomed)));
    let shown = app.channel_ui.dialog.as_ref().unwrap().consent.clone();
    assert_eq!(shown.conversations, 1);

    // Another window adds a second conversation while the dialog is open.
    let arrival = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut chat = durable.cards[0].clone();
    chat.id = arrival;
    chat.kind = CardKind::Chat(chat_session());
    durable.cards.push(chat);
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == doomed)
        .unwrap()
        .cards
        .push(arrival);
    // The open dialog still reports what it was opened with.
    assert_eq!(app.channel_ui.dialog.as_ref().unwrap().consent, shown);

    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(!app.channel_ui.is_deleting(doomed), "nothing is closed");
    let refreshed = app.channel_ui.dialog.as_ref().expect("asked again");
    assert!(refreshed.changed);
    assert_eq!(refreshed.consent.conversations, 2);
    assert!(
        refreshed
            .consent
            .panes
            .iter()
            .any(|(card, _)| *card == arrival)
    );

    // A pane whose session is replaced is a change too.
    let refreshed = refreshed.consent.clone();
    let durable = Arc::make_mut(&mut app.durable);
    let state = durable
        .cards
        .iter_mut()
        .find(|card| card.id == conversation)
        .unwrap();
    state.kind = CardKind::Chat(chat_session());
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(!app.channel_ui.is_deleting(doomed));
    assert_ne!(app.channel_ui.dialog.as_ref().unwrap().consent, refreshed);

    // Confirming what is now shown deletes it.
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    assert!(app.channel_ui.is_deleting(doomed));
}

/// A window whose active channel, "Investigation", holds a live
/// conversation, beside an empty "Migration": (window, doomed, survivor,
/// conversation).
pub(in crate::app) fn channel_with_a_conversation() -> (Cagents, ChannelId, ChannelId, CardId) {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let project = ProjectId::new();
    let doomed = ChannelId::new();
    let survivor = ChannelId::new();
    let conversation = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut chat = durable.cards[0].clone();
    chat.id = conversation;
    chat.kind = crate::model::CardKind::Chat(chat_session());
    chat.title = "Explain the parser".into();
    durable.cards.push(chat);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: doomed,
        project_id: project,
        title: "Investigation".into(),
        ordinal: 0,
        shared: false,
        cards: vec![conversation],
        focused: Some(conversation),
        checkout: None,
    });
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: survivor,
        project_id: project,
        title: "Migration".into(),
        ordinal: 0,
        shared: false,
        cards: Vec::new(),
        focused: None,
        checkout: None,
    });
    durable.active_channel = Some(doomed);
    app.sidebar_model.projects.push(SidebarProject::new(
        project,
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        vec![crate::sidebar::SidebarWorktree::from_durable(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.refresh_sidebar_channels();
    (app, doomed, survivor, conversation)
}

/// `channel_with_a_conversation` with `extra` more empty channels in its
/// project, ranked below the active one: (window, every channel, the
/// conversation).
fn project_of_channels(extra: usize) -> (Cagents, Vec<ChannelId>, CardId) {
    let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
    let project = app.sidebar_model.projects.last().unwrap().id;
    let mut channels = vec![doomed, survivor];
    for ordinal in 0..extra {
        let id = ChannelId::new();
        Arc::make_mut(&mut app.durable)
            .channels
            .push(ProjectChannel {
                title_source: Default::default(),
                id,
                project_id: project,
                title: format!("Channel {ordinal}"),
                ordinal: 0,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        channels.push(id);
    }
    for channel in &mut Arc::make_mut(&mut app.durable).channels {
        if channel.project_id == project {
            channel.shared = true;
        }
    }
    app.refresh_sidebar_channels();
    (app, channels, conversation)
}

/// A member closed before the deletion leaves the channel when the
/// workspace leaves it. The close captures the channel as the leave left
/// it, so its receipt retires the channel rather than refusing it as
/// changed.
#[test]
fn a_member_the_leave_prunes_does_not_refuse_the_close() {
    let (mut app, doomed, _survivor, _conversation) = channel_with_a_conversation();
    let closed = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut card = durable.cards[0].clone();
    card.id = closed;
    card.existence = super::super::project_ui::removed_existence("closed before");
    durable.cards.push(card);
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == doomed)
        .unwrap()
        .cards
        .push(closed);

    drop(app.delete_channel(doomed));
    assert!(
        !app.durable
            .channels
            .iter()
            .find(|channel| channel.id == doomed)
            .unwrap()
            .cards
            .contains(&closed),
        "leaving the channel pruned its closed member"
    );
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Ok(()),
    )));
    assert!(!app.channel_ui.failed.contains_key(&doomed));
    assert!(!channel_exists(&app, doomed), "the channel retired");
}

/// Closing a project takes all its channels in one pass. However many it
/// holds, the sidebar is projected and the workspace saved as often as for
/// one, and the workspace lands once, on the project's worktree, rather
/// than visiting each doomed channel on the way.
#[test]
fn closing_a_project_retires_its_channels_in_one_pass() {
    use super::super::terminal_output_tests::{persists, sidebar_refreshes};
    let close = |extra| {
        let (mut app, channels, conversation) = project_of_channels(extra);
        // With no session to close, every channel retires at once.
        Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == channels[0])
            .unwrap()
            .cards
            .retain(|card| *card != conversation);
        let (saved, refreshed) = (persists(), sidebar_refreshes());
        drop(app.close_shared_project(Path::new("/repo"), &[]));
        let counts = (persists() - saved, sidebar_refreshes() - refreshed);
        assert!(channels.iter().all(|id| !channel_exists(&app, *id)));
        assert!(
            channels
                .iter()
                .all(|id| app.channel_ui.deleted.contains(id))
        );
        assert!(!app.channel_ui.deletion_running());
        assert_eq!(app.durable.active_channel, None);
        assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));
        counts
    };
    let one = close(0);
    assert_eq!(one.1, 2, "the rows show the deletion, then the retirement");
    assert_eq!(close(6), one, "eight channels cost what two do");
}

fn channel_with_starting_terminal() -> (Cagents, ChannelId, CardId) {
    let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
    let mut terminal = *super::close_tests::paired_source().terminal.unwrap();
    terminal.continuity = TerminalContinuity::RelaunchAvailable {
        recipe: terminal.launch.clone(),
        last_exit: None,
    };
    app.card_state_mut(card).unwrap().kind = CardKind::Terminal(terminal);
    app.cards.insert(card, CardRuntime::Loading);
    app.begin_terminal_start(card);
    assert!(app.pending_terminal_spawn(card));

    (app, doomed, card)
}

#[test]
fn channel_deletion_times_out_a_start_and_can_retry_after_it_settles() {
    let (mut app, doomed, card) = channel_with_starting_terminal();
    drop(app.delete_channel(doomed));
    let deadline = app.channel_ui.deleting[&doomed].deadline;
    drop(app.poll_channel_deletion(doomed, deadline, deadline - Duration::from_millis(1)));
    assert!(app.channel_ui.is_deleting(doomed));
    assert!(!app.channel_ui.closing_sessions(doomed));

    drop(app.poll_channel_deletion(doomed, deadline, deadline));
    assert!(channel_exists(&app, doomed));
    assert!(!app.channel_ui.is_deleting(doomed));
    assert!(app.channel_ui.failed[&doomed].contains("did not finish starting"));
    assert!(app.card_state(card).unwrap().existence.is_open());

    drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
    let retry = app.channel_ui.deleting[&doomed].deadline;
    assert!(!app.channel_ui.failed.contains_key(&doomed));
    drop(app.poll_channel_deletion(doomed, deadline, retry));
    assert!(
        app.channel_ui.is_deleting(doomed),
        "a callback for the expired attempt is ignored"
    );

    drop(app.finish_terminal_start(card));
    drop(app.poll_channel_deletion(doomed, retry, Instant::now()));
    assert!(app.channel_ui.closing_sessions(doomed));
}

#[test]
fn a_timed_out_channel_survives_reconciliation_during_project_removal() {
    let (mut app, doomed, card) = channel_with_starting_terminal();
    Arc::make_mut(&mut app.durable)
        .channels
        .iter_mut()
        .find(|channel| channel.id == doomed)
        .unwrap()
        .shared = true;
    app.workspace_model.identity = uuid::Uuid::new_v4();
    drop(app.close_shared_project(Path::new("/repo"), &[]));
    let deadline = app.channel_ui.deleting[&doomed].deadline;
    drop(app.poll_channel_deletion(doomed, deadline, deadline));
    drop(app.reconcile_workspace_model());
    assert!(channel_exists(&app, doomed));
    drop(app.retire_registry_removed_channel(doomed, Removal::Elsewhere));
    assert!(channel_exists(&app, doomed));
    let deletion = app.sidebar_model.projects[0]
        .channels
        .iter()
        .find(|row| row.id == doomed)
        .unwrap()
        .deletion
        .clone();
    assert!(matches!(
        deletion,
        Some(RowDeletion::Failed {
            can_keep: false,
            ..
        })
    ));
    drop(app.handle_channel_ui(Action::DismissFailed(doomed)));
    assert!(app.channel_ui.failed.contains_key(&doomed));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.project_ui.close_in_flight.is_empty());
    drop(app.finish_terminal_start(card));
    drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
    assert!(app.channel_ui.closing_sessions(doomed));
}

/// Each channel of a closing project that still has sessions waits for
/// its own close while the rest retire together. A refused close keeps
/// that channel, and only it, to retry, and the project with it.
#[test]
fn a_closing_projects_refused_channel_stays_retryable_alone() {
    let (mut app, channels, conversation) = project_of_channels(2);
    let doomed = channels[0];
    let project = app.sidebar_model.projects.last().unwrap().id;
    drop(app.close_shared_project(Path::new("/repo"), &[]));
    assert!(channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed));
    assert!(channels[1..].iter().all(|id| !channel_exists(&app, *id)));
    assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));

    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err("the background service refused".into()),
    )));
    assert!(channel_exists(&app, doomed));
    assert!(app.channel_ui.failed.contains_key(&doomed));
    assert!(app.card_state(conversation).unwrap().existence.is_open());
    assert!(app.project_ui.closing.contains_key(&project));
    assert!(
        !app.project_ui.close_in_flight.contains(&project),
        "the project waits for its channel"
    );

    drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
    assert!(app.channel_ui.is_deleting(doomed));
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Ok(()),
    )));
    assert!(!channel_exists(&app, doomed));
    assert!(
        app.project_ui.close_in_flight.contains(&project),
        "the last channel's retirement resumes the project's close"
    );
}

#[test]
fn deleting_a_channel_cancels_stuck_chat_starts_and_pending_admissions_immediately() {
    let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
    let session = super::close_tests::paired_source();
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(session.clone());
    Arc::make_mut(&mut app.durable)
        .pending_chat_admissions
        .insert(card, session.clone());
    drop(app.attach_shared_chat(card, session));
    assert!(app.chat_start_in_flight(card));
    assert!(app.durable.pending_chat_admissions.contains_key(&card));

    drop(app.delete_channel(doomed));
    assert!(
        !app.chat_start_in_flight(card),
        "explicit channel deletion cancels in-flight/stuck chat starts immediately"
    );
    assert!(
        !app.durable.pending_chat_admissions.contains_key(&card),
        "unadmitted pending chat admissions are cleared immediately on deletion"
    );
    assert!(
        app.channel_ui.closing_sessions(doomed),
        "deletion proceeds straight to closing sessions without waiting on start timeout"
    );
    assert!(app.channel_ui.failed.is_empty());

    let operation = app.channel_ui.close_operation(doomed);
    drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
    assert!(app.channel_ui.failed.is_empty());
    assert!(!channel_exists(&app, doomed));
}

/// The reader wrote in a pane whose saved conversation was still connecting
/// when they deleted its channel, beside a file its device hadn't received.
#[test]
fn deleting_a_channel_keeps_what_was_written_in_a_chat_still_connecting() {
    for closes in [true, false] {
        let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
        let session = super::close_tests::paired_source();
        app.card_state_mut(card).unwrap().kind = CardKind::Chat(session.clone());
        Arc::make_mut(&mut app.durable)
            .chat_drafts
            .insert(card, "Compare both parsers".into());
        app.chat_ui = super::super::chat_ui::State::for_workspace(&app.durable);
        drop(app.attach_shared_chat(card, session));
        assert!(app.chat_start_in_flight(card));
        app.leave_attachment_unsent(card);

        drop(app.delete_channel(doomed));
        assert!(!app.chat_start_in_flight(card));
        let operation = app.channel_ui.close_operation(doomed);
        let answer = if closes {
            Ok(())
        } else {
            Err("The daemon did not answer".into())
        };
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, answer)));
        assert_eq!(channel_exists(&app, doomed), !closes);
        let kept = app.durable.kept_chat_drafts.get(&card);
        assert_eq!(
            kept.map(|kept| kept.text.as_str()),
            closes.then_some("Compare both parsers")
        );
        assert_eq!(kept.is_some_and(|kept| kept.unsent_attachments), closes);
        assert_eq!(
            app.notices
                .recent()
                .any(|entry| entry.notice.message.contains("until this window closes")),
            closes
        );
        // The window still waits for the start it gave up. Only an open pane's
        // attachment holds it after that.
        assert_eq!(app.parked_chat_restart_blocker().is_none(), closes);
        assert_eq!(
            app.persistent_workspace()
                .chat_drafts
                .get(&card)
                .map(String::as_str),
            (!closes).then_some("Compare both parsers"),
            "it stays in the pane of a channel that could not be deleted"
        );
    }
}

/// The service was still preparing a conversation being reopened with what
/// its last pane had not sent.
#[test]
fn deleting_a_channel_keeps_the_draft_a_reopening_chat_was_bringing_back() {
    for closes in [true, false] {
        let (mut app, doomed, _survivor, beside) = channel_with_a_conversation();
        let closed = CardId::new();
        let card = app.place_reopening_beside(beside, closed, super::close_tests::paired_source());
        assert!(app.reopen_preparing(card));
        let channel = Arc::make_mut(&mut app.durable)
            .channels
            .iter_mut()
            .find(|channel| channel.id == doomed)
            .unwrap();
        if !channel.cards.contains(&card) {
            channel.cards.push(card);
        }
        Arc::make_mut(&mut app.durable).kept_chat_drafts.insert(
            closed,
            crate::model::KeptChatDraft {
                text: "Compare both parsers".into(),
                closed_at_unix_ms: super::super::unix_millis(),
                ..Default::default()
            },
        );

        drop(app.delete_channel(doomed));
        assert!(!app.reopen_pending(card));
        let operation = app.channel_ui.close_operation(doomed);
        let answer = if closes {
            Ok(())
        } else {
            Err("The daemon did not answer".into())
        };
        drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, answer)));
        assert_eq!(channel_exists(&app, doomed), !closes);
        let kept = &app.durable.kept_chat_drafts;
        assert!(!kept.contains_key(&closed));
        assert_eq!(
            kept.get(&card).map(|kept| kept.text.as_str()),
            closes.then_some("Compare both parsers")
        );
        assert_eq!(
            app.persistent_workspace()
                .chat_drafts
                .get(&card)
                .map(String::as_str),
            (!closes).then_some("Compare both parsers"),
            "it is in the pane of a channel that could not be deleted"
        );
    }
}

#[test]
fn benign_chat_descriptor_churn_during_close_does_not_fail_channel_deletion() {
    use crate::model::{
        BootId, HostIncarnation, HostSessionId, HostSessionProof, TerminalContinuity, TerminalExit,
    };

    let (mut app, doomed, _survivor, card) = channel_with_a_conversation();
    let mut paired = super::close_tests::paired_source();
    paired.launch.session_id = None;
    paired.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    paired.owned_codex_listener = Some(crate::chat::OwnedCodexListener {
        socket: "/owned/control.sock".into(),
        allocator: HostSessionProof {
            host_session_id: HostSessionId::new("owner"),
            host_incarnation: HostIncarnation::new("incarnation"),
            boot_id: BootId::new("boot"),
        },
    });
    paired.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("owner"),
        host_incarnation: HostIncarnation::new("incarnation"),
        boot_id: BootId::new("boot"),
    });
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(paired.clone());

    drop(app.delete_channel(doomed));
    assert!(app.channel_ui.closing_sessions(doomed));
    let operation = app.channel_ui.close_operation(doomed);

    // Simulate benign teardown projection churn while closing:
    // continuity downgraded, listener/proof cleared, recorded session_id
    // arrived, and paired terminal transitioned to Exited.
    let mut churned = paired.clone();
    churned.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    churned.owned_codex_listener = None;
    churned.proof = None;
    churned.launch.session_id = Some("recorded-session".into());
    if let Some(terminal) = churned.terminal.as_mut() {
        terminal.continuity = TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 0,
            },
        };
    }
    app.card_state_mut(card).unwrap().kind = CardKind::Chat(churned);

    drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
    assert!(
        app.channel_ui.failed.is_empty(),
        "benign teardown churn must not fail channel deletion: {:?}",
        app.channel_ui.failed
    );
    assert!(!channel_exists(&app, doomed));

    // A genuinely replaced conversation (different ID or different recorded
    // session_id) must still refuse.
    let mut replaced = paired.clone();
    replaced.id = crate::model::TerminalId::new();
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(paired.clone()),
        &CardKind::Chat(replaced)
    ));
    let mut recorded = paired.clone();
    recorded.launch.session_id = Some("session-a".into());
    let mut different_recorded = recorded.clone();
    different_recorded.launch.session_id = Some("session-b".into());
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(recorded),
        &CardKind::Chat(different_recorded)
    ));

    // Live-owner promotion or incarnation replacement on the same ID must
    // never pass as benign teardown churn.
    let mut bare = paired.clone();
    bare.proof = None;
    bare.owned_codex_listener = None;
    bare.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
    let mut promoted_proof = bare.clone();
    promoted_proof.proof = paired.proof.clone();
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(bare.clone()),
        &CardKind::Chat(promoted_proof)
    ));
    let mut promoted_listener = bare.clone();
    promoted_listener.owned_codex_listener = paired.owned_codex_listener.clone();
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(bare.clone()),
        &CardKind::Chat(promoted_listener)
    ));
    let mut promoted_continuity = bare.clone();
    promoted_continuity.native_continuity = crate::chat::NativeContinuity::Durable {
        provider_version: "0.157.1".into(),
    };
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(bare),
        &CardKind::Chat(promoted_continuity)
    ));
    let mut new_incarnation = paired.clone();
    new_incarnation.proof = Some(HostSessionProof {
        host_session_id: HostSessionId::new("owner"),
        host_incarnation: HostIncarnation::new("incarnation-2"),
        boot_id: BootId::new("boot"),
    });
    assert!(!closed_channel_source_matches(
        &CardKind::Chat(paired),
        &CardKind::Chat(new_incarnation)
    ));
}

#[test]
fn already_gone_close_errors_are_distinguished_from_real_daemon_refusals() {
    for benign in [
        "Session not found",
        "Conversation already closed",
        "Owner already retired",
        "The conversation is not hosted",
        "Process already exited",
    ] {
        assert!(
            is_already_gone_close_error(benign),
            "expected benign already-gone error: {benign}"
        );
    }
    for real in [
        "the background service refused",
        "The native actor still owns work; use its existing close path",
        "fixture retirement unavailable",
        "Cannot reach the background service to close its chats and terminals",
    ] {
        assert!(
            !is_already_gone_close_error(real),
            "real refusal must not be treated as already gone: {real}"
        );
    }
}

#[test]
fn peer_project_close_resumes_after_channel_editor_is_clean() {
    use crate::repository_widget::{EditorAction, EditorEdit, RepositoryRuntime};

    let (mut app, registered, conversation, editor) = channel_with_an_editor(|card| {
        RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
    });
    let project = app.sidebar_model.projects.last().unwrap().id;
    let repository = PathBuf::from("/repo");
    let unpublished = app.durable.channels[1].id;
    let unpublished_card = CardId::new();
    let mut unpublished_state = app.card_state(conversation).unwrap().clone();
    unpublished_state.id = unpublished_card;
    unpublished_state.kind = CardKind::Chat(chat_session());
    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.push(unpublished_state.clone());
    durable.channels[1].cards.push(unpublished_card);
    durable.channels[1].focused = Some(unpublished_card);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: editor,
            action: EditorAction::Edit(EditorEdit::Insert('!')),
        })),
    );
    assert!(app.editor_holds_unsaved_work(editor));

    drop(app.close_shared_project(&repository, &[registered]));
    drop(app.retire_registry_removed_channel(registered, Removal::Elsewhere));
    assert!(app.channel_ui.was_deleted(registered));
    assert!(app.editor_holds_unsaved_work(editor));
    assert!(!app.channel_ui.is_deleting(registered));
    assert!(!app.channel_ui.failed.contains_key(&registered));
    assert!(!app.project_ui.close_in_flight.contains(&project));

    drop(app.update(Message::Repository(RepositoryAction::Undo { card: editor })));
    assert!(!app.editor_holds_unsaved_work(editor));
    assert!(app.channel_ui.closing_sessions(registered));

    drop(app.handle_channel_ui(Action::SessionsClosed(
        registered,
        app.channel_ui.close_operation(registered),
        Ok(()),
    )));
    assert!(!channel_exists(&app, registered));
    assert!(app.project_ui.close_in_flight.contains(&project));
    let generation = app.project_ui.close_generation[&project];
    drop(
        app.handle_project_action(project_ui::Action::ProjectSessionsClosed(
            project,
            generation,
            Ok(project_ui::ProjectSessionClosure::for_roots(vec![
                repository,
            ])),
        )),
    );
    assert!(app.sidebar_model.project(project).is_none());
    assert!(app.channel_ui.was_deleted(registered));
    assert!(channel_exists(&app, unpublished));
    assert_eq!(app.card_state(unpublished_card), Some(&unpublished_state));
}

#[test]
fn peer_project_close_waits_for_an_accepted_pane_close() {
    use crate::repository_widget::{EditorAction, EditorEdit, RepositoryRuntime};

    let (mut app, registered, _, editor) = channel_with_an_editor(|card| {
        RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0
    });
    let pane = WorkspaceCard::new(editor, "Editor", CardWidth::Fraction(0.5)).unwrap();
    app.workspace.add_card(pane, 1, true).unwrap();
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: editor,
            action: EditorAction::Edit(EditorEdit::Insert('!')),
        })),
    );
    assert!(app.editor_holds_unsaved_work(editor));
    drop(app.close_shared_project(Path::new("/repo"), &[registered]));
    // A pane's ordinary close has reserved the strip but has yet to run
    // CommitClose when the editor reports that its buffer is clean.
    app.workspace.request_close(editor).unwrap();
    drop(app.update(Message::Repository(RepositoryAction::Undo { card: editor })));
    assert!(!app.editor_holds_unsaved_work(editor));
    assert!(!app.channel_ui.is_deleting(registered));
    assert_eq!(app.workspace.pending_close().unwrap().unmounting, editor);

    drop(app.update(Message::CommitClose(editor)));
    assert!(!app.card_state(editor).unwrap().existence.is_open());
    assert!(app.channel_ui.closing_sessions(registered));
}

/// Removing a project removes its channels from the registry while this
/// window is still closing their sessions. The window's own deletion
/// finishes each one, rather than retiring it as a peer's deletion and
/// then refusing its own receipt as changed (#4492).
#[test]
fn a_project_removal_finishes_its_channels_as_this_windows_deletion() {
    use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
    use crate::workspace_model::{ModelEdit, delta::EditEffects};
    let (mut app, channels, conversation) = project_of_channels(0);
    let doomed = channels[0];
    let project = app.sidebar_model.projects.last().unwrap().id;
    let repository = PathBuf::from("/repo");
    drop(app.close_shared_project(&repository, &[]));
    assert!(app.channel_ui.closing_sessions(doomed));
    let operation = app.channel_ui.close_operation(doomed);
    let sequence = app.workspace_model.sequence + 1;
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::CloseConfirmedProject {
            repository: repository.clone(),
            channels: channels.iter().copied().collect(),
        },
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            effects: EditEffects {
                removed_projects: vec![repository],
                removed_channels: channels.clone(),
                ..Default::default()
            },
            ..Default::default()
        },
    }));
    assert!(
        channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed),
        "the deletion under way owns the channel"
    );

    app.status = None;
    drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
    assert!(app.status.is_none(), "{:?}", app.status);
    assert!(!channel_exists(&app, doomed));
    assert!(!app.channel_ui.deletion_unsettled());
    assert!(!app.card_state(conversation).unwrap().existence.is_open());
    assert!(
        app.project_ui.close_in_flight.contains(&project),
        "the project's close goes on"
    );
}

#[test]
fn a_replayed_creation_of_a_closed_project_channel_closes_its_session() {
    use super::super::workspace_model_sync::ModelUpdate;
    use crate::workspace_model::delta::{EditEffects, EditReceipt};

    let (mut app, id, _, card) = channel_with_a_conversation();
    app.workspace_model.identity = uuid::Uuid::new_v4();
    drop(app.apply_workspace_model_update(ModelUpdate::Committed {
        receipt: EditReceipt {
            identity: app.workspace_model.identity,
            sequence: app.workspace_model.sequence + 1,
            effects: EditEffects {
                removed_channels: vec![id],
                ..Default::default()
            },
        },
        edit: ModelEdit::CreateChannel {
            id,
            repository: "/repo".into(),
            title: String::new(),
            title_source: Default::default(),
            checkout: None,
        },
        views: Default::default(),
    }));
    assert!(app.channel_ui.closing_sessions(id));
    assert!(app.card_state(card).unwrap().existence.is_open());
    drop(app.handle_channel_ui(Action::SessionsClosed(
        id,
        app.channel_ui.close_operation(id),
        Err("fixture refused the close".into()),
    )));
    drop(app.reconcile_workspace_model());
    assert!(channel_exists(&app, id));
    assert!(app.card_state(card).unwrap().existence.is_open());
    assert!(app.project_ui.closing.is_empty());
    let row = app.sidebar_model.projects[0]
        .channels
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(matches!(
        row.deletion,
        Some(RowDeletion::Failed {
            can_keep: false,
            ..
        })
    ));
    drop(app.handle_channel_ui(Action::DismissFailed(id)));
    assert!(app.channel_ui.failed.contains_key(&id));
    drop(app.handle_channel_ui(Action::RetryFailed(id)));
    drop(app.handle_channel_ui(Action::SessionsClosed(
        id,
        app.channel_ui.close_operation(id),
        Ok(()),
    )));
    assert!(!channel_exists(&app, id));
    assert!(!app.card_state(card).unwrap().existence.is_open());
}

/// A channel deleted while the background service is away comes back if the
/// window closes first, which closing says.
#[test]
fn closing_names_a_deletion_the_unreachable_service_never_took() {
    let (mut app, _doomed, survivor, _card) = channel_with_a_conversation();
    let (publisher, requests) = test_model_channel();
    app.workspace_model_tx = publisher;
    app.workspace_model
        .channels
        .push(crate::workspace_model::ModelChannel {
            id: survivor,
            repository: "/repo".into(),
            title: "Migration".into(),
            title_source: Default::default(),
            ordinal: 1,
            checkout: None,
            internal: false,
            agent_title: None,
        });
    app.daemon_health_ui.health = super::super::tests::DAEMON_OUTAGE;
    drop(app.delete_channel(survivor));
    assert!(app.channel_ui.deletion_asked(survivor));
    let lost = app.unsent_changes_at_close().unwrap();
    assert!(
        lost.ends_with("deleting the channel “Migration”."),
        "{lost}"
    );
    while requests.try_recv().is_ok() {}
    assert_eq!(app.unsent_changes_at_close(), None);
}

/// Another window can delete a channel, or remove its project, while
/// this window is already deleting it. The registry drops the channel's
/// shared view with it, after this window captured its panes as shared;
/// the deletion still finishes as this window's own (#4492).
#[test]
fn a_channel_the_registry_drops_mid_deletion_finishes_its_deletion() {
    use super::super::workspace_model_sync::{EdgeChanges, ModelUpdate};
    use crate::workspace_model::{
        ModelEdit,
        delta::{EditEffects, ViewChanges},
        views::{Pane, Scope, View},
    };
    let (mut app, doomed, _survivor, conversation) = channel_with_a_conversation();
    let card = app.card_state(conversation).unwrap().clone();
    app.workspace_model.views.push(View {
        scope: Scope::Channel(doomed),
        revision: 1,
        panes: vec![Pane::from_card(&card, Some("/repo".into())).unwrap()],
        retired: Vec::new(),
        chat_pane_successions: Vec::new(),
    });
    drop(app.delete_channel(doomed));
    assert!(app.channel_ui.closing_sessions(doomed));
    let operation = app.channel_ui.close_operation(doomed);

    let sequence = app.workspace_model.sequence + 1;
    drop(app.apply_workspace_model_update(ModelUpdate::Changed {
        sequence,
        edit: ModelEdit::DeleteChannel { id: doomed },
        changes: EdgeChanges {
            identity: Some(app.workspace_model.identity),
            views: ViewChanges {
                sequence,
                removed: vec![(Scope::Channel(doomed), 1)],
                ..Default::default()
            },
            effects: EditEffects {
                removed_channels: vec![doomed],
                ..Default::default()
            },
        },
    }));
    assert!(channel_exists(&app, doomed) && app.channel_ui.is_deleting(doomed));
    assert!(
        !app.workspace_model
            .views
            .iter()
            .any(|view| view.scope == Scope::Channel(doomed))
    );

    app.status = None;
    drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
    assert!(app.status.is_none(), "{:?}", app.status);
    assert!(!channel_exists(&app, doomed));
    assert!(!app.channel_ui.deletion_unsettled());
}

/// Should anything else retire a channel while its deletion closes its
/// sessions, the close's receipt finds the deletion done (#4492).
#[test]
fn a_channel_retired_while_its_sessions_close_is_not_refused_as_changed() {
    let (mut app, channels, _) = project_of_channels(0);
    let doomed = channels[0];
    drop(app.close_shared_project(Path::new("/repo"), &[]));
    let operation = app.channel_ui.close_operation(doomed);
    drop(app.retire_peer_channel(doomed, Vec::new(), Removal::Elsewhere));
    app.status = None;
    drop(app.handle_channel_ui(Action::SessionsClosed(doomed, operation, Ok(()))));
    assert!(app.status.is_none(), "{:?}", app.status);

    // A close that failed still says so, though no channel is left to
    // retry.
    let (mut app, channels, _) = project_of_channels(0);
    let doomed = channels[0];
    drop(app.close_shared_project(Path::new("/repo"), &[]));
    let operation = app.channel_ui.close_operation(doomed);
    drop(app.retire_peer_channel(doomed, Vec::new(), Removal::Elsewhere));
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        operation,
        Err("the background service refused".into()),
    )));
    let notice = app.status.as_ref().expect("the failed close is reported");
    assert_eq!(
        notice.details.as_deref(),
        Some("the background service refused"),
        "{notice:?}"
    );
}

/// Clicking down the channel list changes where this window is and
/// nothing else, so the clicks are saved once, after the burst, instead of
/// each one projecting and copying the whole workspace on the UI thread.
/// Showing a channel on the way back from a change is still saved at once.
#[test]
fn opening_channels_from_the_sidebar_saves_once_after_the_burst() {
    use super::super::terminal_output_tests::persists;
    let (mut app, first, second, _) = channel_with_a_conversation();
    let durable = Arc::make_mut(&mut app.durable);
    let mut other = durable.cards[0].clone();
    other.id = CardId::new();
    other.kind = crate::model::CardKind::Chat(chat_session());
    durable.cards.push(other.clone());
    durable
        .channels
        .iter_mut()
        .find(|channel| channel.id == second)
        .unwrap()
        .cards
        .push(other.id);
    app.refresh_sidebar_channels();
    drop(app.select_channel(first));
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));

    let saved = persists();
    let mut armed = None;
    for channel in [second, first, second] {
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: channel,
        })));
        assert_eq!(app.durable.active_channel, Some(channel));
        assert_eq!(app.workspace.order().collect::<Vec<_>>().len(), 1);
        assert_eq!(persists(), saved, "a click alone waits for the burst");
        assert!(app.navigation_save.is_some());
        // The burst's first click arms the one timer; later clicks don't
        // push it back, so a long burst is still saved within the delay.
        let generation = *armed.get_or_insert(app.navigation_save_generation);
        assert_eq!(app.navigation_save_generation, generation);
    }
    let burst = app.navigation_save_generation;
    drop(app.update(Message::NavigationSaveDue(burst)));
    assert_eq!(persists(), saved + 1, "the burst is saved once");
    assert!(app.navigation_save.is_none());

    // A timer armed for a burst some other save already wrote does not
    // cut the next burst short.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    drop(app.select_channel(second));
    assert_eq!(persists(), saved + 2, "a programmatic switch saves at once");
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    let stale = app.navigation_save_generation - 1;
    drop(app.update(Message::NavigationSaveDue(stale)));
    assert_eq!(persists(), saved + 2, "the earlier burst's timer is spent");
    assert!(app.navigation_save.is_some());
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert_eq!(persists(), saved + 3);
    assert_eq!(app.durable.active_channel, Some(first));
}

/// The deferred save of a sidebar click writes where the window is, which
/// the click already projected, so it projects nothing more. A save that
/// also changes what a channel holds projects everything. The projection
/// oracle checks both against the full projection.
#[test]
fn a_navigation_save_projects_only_what_it_changed() {
    use super::super::terminal_output_tests::projections;
    let (mut app, first, second, _) = channel_with_a_conversation();
    drop(app.select_channel(first));
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: second,
    })));
    assert!(app.navigation_save.is_some());
    let projected = projections();
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert!(app.navigation_save.is_none(), "the save ran");
    assert_eq!(projections(), projected, "nothing left to project");

    // A pane closed since the click leaves its channel at the save.
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: first,
    })));
    let closed = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.id == first)
        .unwrap()
        .cards[0];
    app.card_state_mut(closed).unwrap().existence =
        super::super::project_ui::removed_existence("closed by the test");
    let projected = projections();
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert!(
        !app.durable
            .channels
            .iter()
            .any(|channel| channel.cards.contains(&closed))
    );
    assert_eq!(projections(), projected + 1, "the channel's panes changed");
}

/// A channel's conversations are reachable nowhere else, so deleting one
/// has to take them with it, say so first, and leave the workspace on a
/// scope that still exists.
#[test]
fn deleting_the_active_channel_retires_its_chats_and_lands_on_a_survivor() {
    let (mut app, doomed, survivor, conversation) = channel_with_a_conversation();
    assert_eq!(app.sidebar_model.projects[0].channels.len(), 2);
    app.chat_ui = super::super::chat_ui::State::with_drafts(HashMap::from([(
        conversation,
        "Channel draft".to_owned(),
    )]));

    // Asking is not doing: a channel holding a live conversation says what
    // it is about to close before it closes anything.
    let _ = app.handle_channel_ui(Action::Delete(doomed));
    assert!(app.modal_is_open(), "deletion confirms before it destroys");
    assert!(
        app.dialog().is_some(),
        "and the confirmation reaches the frame the runtime mounts"
    );
    assert!(app.durable.channels.iter().any(|row| row.id == doomed));

    let _ = app.handle_channel_ui(Action::ConfirmDelete);
    assert!(app.channel_ui.is_deleting(doomed));
    let _ = app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Ok(()),
    ));
    assert!(
        !app.durable.channels.iter().any(|row| row.id == doomed),
        "the confirmed deletion removes the channel"
    );
    assert_eq!(
        app.durable.active_channel,
        Some(survivor),
        "a deleted scope cannot stay selected, so a surviving sibling takes over"
    );
    let chat = app
        .durable
        .cards
        .iter()
        .find(|card| card.id == conversation)
        .expect("the card is tombstoned rather than forgotten");
    assert!(
        !chat.existence.is_open(),
        "a chat that lived only in the channel goes with it"
    );
    assert_eq!(
        app.persistent_workspace().kept_chat_drafts[&conversation].text,
        "Channel draft"
    );
    assert_eq!(app.sidebar_model.projects[0].channels.len(), 1);
    assert_eq!(
        app.durable.active_worktree, app.active_workspace,
        "the deletion persisted the workspace it left behind"
    );
}

/// Under a search, the workspace lands on the neighbour the sidebar
/// still draws, rather than on a sibling the search hides, which would
/// leave nothing in the list marked as shown.
#[test]
fn deleting_the_active_channel_under_a_search_lands_on_a_drawn_neighbour() {
    for (query, drawn_lands) in [("", false), ("investigation", true)] {
        let (mut app, doomed, survivor, _) = channel_with_a_conversation();
        let project = app.sidebar_model.projects.last().unwrap().id;
        let drawn = ChannelId::new();
        {
            let durable = Arc::make_mut(&mut app.durable);
            for channel in &mut durable.channels {
                channel.ordinal = if channel.id == doomed { 2 } else { 1 };
            }
            durable.channels.push(ProjectChannel {
                title_source: Default::default(),
                id: drawn,
                project_id: project,
                title: "Investigation notes".into(),
                ordinal: 3,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            });
        }
        app.refresh_sidebar_channels();
        drop(app.update(Message::Sidebar(SidebarAction::SearchChanged(query.into()))));

        let _ = app.handle_channel_ui(Action::Delete(doomed));
        let _ = app.handle_channel_ui(Action::ConfirmDelete);
        assert_eq!(
            app.durable.active_channel,
            Some(if drawn_lands { drawn } else { survivor }),
            "searching {query:?}"
        );
    }
}

/// The confirmation says what deleting closes, what can be opened again and
/// where, and what is gone.
#[test]
fn a_deletion_says_what_closes_and_what_can_be_opened_again() {
    let consent = |chats: usize, terminals: usize| Consent {
        panes: (0..chats)
            .map(|_| {
                (
                    CardId::new(),
                    PaneSource::Chat(crate::model::TerminalId::new()),
                )
            })
            .chain((0..terminals).map(|_| {
                (
                    CardId::new(),
                    PaneSource::Terminal(crate::model::TerminalId::new()),
                )
            }))
            .collect(),
        conversations: chats + terminals,
        unsaved: Vec::new(),
    };
    let note = |chats, terminals| {
        let consent = consent(chats, terminals);
        closing_note(1, consent.chats(), consent.terminals())
    };
    assert_eq!(note(0, 0), "No chats or terminals are open in it.");
    assert_eq!(
        note(1, 0),
        "This stops and closes a chat. You can open the chat again from Resume chat in the new tab (+) menu. \
         The channel can't be brought back."
    );
    assert_eq!(
        note(0, 2),
        "This stops and closes 2 terminals. The channel and its terminals can't be brought back."
    );
    assert_eq!(
        note(3, 1),
        "This stops and closes 3 chats and a terminal. You can open the chats again from Resume chat in the new tab (+) menu. \
         The channel and its terminal can't be brought back."
    );
    assert_eq!(
        closing_note(2, 0, 1),
        "This stops and closes a terminal. The channels and their terminal can't be brought back."
    );
}

/// Confirming a deletion lets the window go on while the channel's
/// sessions close (#264): the confirmation is gone, the workspace has
/// already left the channel, and its row says what is happening. A
/// failure stays on the row, which runs the deletion again.
#[test]
fn a_channel_deletion_runs_behind_its_row_and_a_failure_is_retried_from_there() {
    let (mut app, doomed, survivor, _) = channel_with_a_conversation();
    let deletion = |app: &Cagents| {
        app.sidebar_model.projects[0]
            .channels
            .iter()
            .find(|row| row.id == doomed)
            .unwrap()
            .deletion
            .clone()
    };

    let _ = app.handle_channel_ui(Action::Delete(doomed));
    let _ = app.handle_channel_ui(Action::ConfirmDelete);
    assert!(!app.modal_is_open() && app.dialog().is_none());
    assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
    assert_eq!(app.durable.active_channel, Some(survivor));

    // Nothing reopens or deletes it twice while its sessions close.
    let _ = app.handle_channel_ui(Action::Open(doomed));
    assert_eq!(app.durable.active_channel, Some(survivor));
    let _ = app.handle_channel_ui(Action::Delete(doomed));
    assert!(app.dialog().is_none());
    let _ = app.handle_channel_ui(Action::RetryFailed(doomed));
    assert!(app.channel_ui.is_deleting(doomed));

    let _ = app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err("the daemon is unreachable".into()),
    ));
    assert!(!app.channel_ui.is_deleting(doomed));
    assert_eq!(
        deletion(&app),
        Some(RowDeletion::Failed {
            reason: "the daemon is unreachable".into(),
            can_keep: true,
            review: false,
        })
    );
    assert_eq!(
        app.status
            .as_ref()
            .map(|notice| (notice.message.as_str(), notice.details.as_deref())),
        Some((
            "Could not delete Investigation",
            Some("the daemon is unreachable")
        ))
    );
    assert!(app.durable.channels.iter().any(|row| row.id == doomed));

    let _ = app.handle_channel_ui(Action::RetryFailed(doomed));
    assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
    let _ = app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err("the daemon is still unreachable".into()),
    ));

    // Asked to delete it again, the dialog says why the last attempt
    // failed, and confirming there retries it.
    let _ = app.handle_channel_ui(Action::Delete(doomed));
    assert_eq!(
        app.channel_ui
            .dialog
            .as_ref()
            .and_then(|dialog| dialog.failure.as_deref()),
        Some("the daemon is still unreachable")
    );
    let _ = app.handle_channel_ui(Action::ConfirmDelete);
    assert_eq!(deletion(&app), Some(RowDeletion::Deleting));
    let _ = app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Ok(()),
    ));
    assert!(!app.durable.channels.iter().any(|row| row.id == doomed));
}

/// A failed deletion the user decides to live with is put away from its
/// row: the channel stays, and its row stops asking. One still under way
/// is not the row's to dismiss.
#[test]
fn channel_close_transport_failure_keeps_the_local_request_visible() {
    use crate::app::tests::{DAEMON_OUTAGE, DAEMON_OUTAGE_ERROR};

    for (requested, already_removed) in [(true, false), (true, true), (false, false)] {
        let (mut app, doomed, _, _) = channel_with_a_conversation();
        if requested {
            drop(app.handle_channel_ui(Action::Delete(doomed)));
            drop(app.handle_channel_ui(Action::ConfirmDelete));
        } else {
            drop(app.delete_project_channels(vec![doomed]));
        }
        if already_removed {
            drop(app.retire_peer_channel(doomed, Vec::new(), Removal::Elsewhere));
        }
        drop(app.handle_channel_ui(Action::SessionsClosed(
            doomed,
            app.channel_ui.close_operation(doomed),
            Err(DAEMON_OUTAGE_ERROR.into()),
        )));
        let notice = app.status.take().unwrap();
        let heading = if already_removed {
            "The channel was removed, but closing its chats and terminals failed"
        } else {
            "Could not delete Investigation"
        };
        assert!(notice.message.starts_with(heading));
        assert_eq!(notice.replaced_by(&DAEMON_OUTAGE), !requested);
    }
}

/// Retrying a failed deletion withdraws the last attempt's report, so a
/// retry that then succeeds leaves no failure behind in the notices.
#[test]
fn retrying_a_failed_channel_deletion_withdraws_its_report() {
    use crate::app::tests::DAEMON_OUTAGE_ERROR;

    let (mut app, doomed, _, _) = channel_with_a_conversation();
    drop(app.handle_channel_ui(Action::Delete(doomed)));
    drop(app.handle_channel_ui(Action::ConfirmDelete));
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err(DAEMON_OUTAGE_ERROR.into()),
    )));
    let report = app.status.take().unwrap();
    assert_eq!(report.key, Some(NoticeKey::ChannelDelete(doomed)));
    assert_eq!(
        report.details.as_deref(),
        Some(format!("Try again once cagents reconnects.\n{DAEMON_OUTAGE_ERROR}").as_str())
    );
    app.notices.record(report.clone());

    drop(app.handle_channel_ui(Action::RetryFailed(doomed)));
    assert!(app.channel_ui.is_deleting(doomed));
    assert!(app.notices.entries.is_empty() && app.status.is_none());

    // Declining the retry from the row puts its report away too.
    drop(app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err(DAEMON_OUTAGE_ERROR.into()),
    )));
    app.notices.record(app.status.take().unwrap());
    drop(app.handle_channel_ui(Action::DismissFailed(doomed)));
    assert!(app.notices.entries.is_empty());
}

#[test]
fn a_failed_channel_deletion_is_dismissed_from_its_row() {
    let (mut app, doomed, _, _) = channel_with_a_conversation();
    let deletion = |app: &Cagents| {
        app.sidebar_model.projects[0]
            .channels
            .iter()
            .find(|row| row.id == doomed)
            .unwrap()
            .deletion
            .clone()
    };

    let _ = app.handle_channel_ui(Action::Delete(doomed));
    let _ = app.handle_channel_ui(Action::ConfirmDelete);
    let _ = app.handle_channel_ui(Action::DismissFailed(doomed));
    assert_eq!(deletion(&app), Some(RowDeletion::Deleting));

    let _ = app.handle_channel_ui(Action::SessionsClosed(
        doomed,
        app.channel_ui.close_operation(doomed),
        Err("the daemon is unreachable".into()),
    ));
    assert!(matches!(deletion(&app), Some(RowDeletion::Failed { .. })));

    let _ = app.handle_channel_ui(Action::DismissFailed(doomed));
    assert_eq!(deletion(&app), None);
    assert!(app.channel_ui.failed.is_empty());
    assert!(app.durable.channels.iter().any(|row| row.id == doomed));
}

#[test]
fn a_visiting_settings_pane_is_not_what_a_channel_holds() {
    let mut app = super::super::tests::context_inspector_test_app(true);
    let channel = ChannelId::new();
    let conversation = CardId::new();
    let settings = CardId::new();
    let durable = Arc::make_mut(&mut app.durable);
    let mut chat = durable.cards[0].clone();
    chat.id = conversation;
    chat.kind = CardKind::Chat(chat_session());
    let mut pane = durable.cards[0].clone();
    pane.id = settings;
    pane.kind = CardKind::Settings;
    pane.title = "Settings".into();
    durable.cards.extend([chat, pane]);
    durable.channels.push(ProjectChannel {
        title_source: Default::default(),
        id: channel,
        project_id: ProjectId::new(),
        title: "Investigation".into(),
        ordinal: 0,
        shared: true,
        cards: vec![conversation, settings],
        focused: Some(settings),
        checkout: None,
    });
    app.cards.insert(settings, CardRuntime::Settings);

    // Closing the window's settings pane must not delete a channel that
    // every window shares, and with it their conversations.
    assert!(app.channels_emptied_by(&[settings]).is_empty());
    // Nor does it keep a channel whose conversations are all gone.
    assert_eq!(app.channels_emptied_by(&[conversation]), [channel]);
    assert!(app.channel_has_open_card(channel));
    Arc::make_mut(&mut app.durable).cards[1].existence =
        super::super::project_ui::removed_existence("closed fixture");
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "project".into(),
        "/repo".into(),
        Vec::new(),
        Vec::new(),
    ));
    Arc::make_mut(&mut app.durable).channels[0].project_id = app.sidebar_model.projects[0].id;
    app.refresh_sidebar_channels();
    assert!(
        !app.sidebar_model.projects[0].channels[0].has_panes,
        "the sidebar mutes a channel only settings is visiting"
    );
    Arc::make_mut(&mut app.durable).cards[1].existence =
        super::super::project_ui::removed_existence("closed fixture");
    assert!(!app.channel_has_open_card(channel));

    // When the channel goes, the pane outlives it rather than vanishing
    // from under the user; it is simply nobody's channel any more.
    let _ = app.handle_channel_ui(Action::Delete(channel));
    assert!(!app.durable.channels.iter().any(|row| row.id == channel));
    assert!(app.card_state(settings).unwrap().existence.is_open());
    assert!(matches!(
        app.cards.get(&settings),
        Some(CardRuntime::Settings)
    ));
}

#[test]
fn agent_leads_recognizes_occupied_console_terminals() {
    use crate::model::{AgentId, TerminalContinuity};

    let mut app = super::super::tests::context_inspector_test_app(true);
    let console = app.durable.cards[0].id;
    let chat = CardId::new();
    {
        let durable = Arc::make_mut(&mut app.durable);
        let CardKind::Terminal(session) = &mut durable.cards[0].kind else {
            panic!("the fixture's first card is a terminal");
        };
        session.launch.program = "cagents".into();
        session.launch.arguments =
            vec!["agent".into(), "console".into(), AgentId::new().to_string()];
        session.continuity = TerminalContinuity::RelaunchAvailable {
            recipe: session.launch.clone(),
            last_exit: None,
        };
        let mut chat_card = durable.cards[0].clone();
        chat_card.id = chat;
        chat_card.kind = CardKind::Chat(chat_session());
        durable.cards.push(chat_card);
    }

    let mut channel = ProjectChannel {
        id: ChannelId::new(),
        project_id: ProjectId::new(),
        title: "Console parser audit".into(),
        title_source: crate::model::ChannelTitleSource::Provider,
        ordinal: 0,
        shared: true,
        cards: vec![console, chat],
        focused: Some(console),
        checkout: None,
    };

    assert!(
        app.agent_leads(&channel, chat),
        "an occupied console terminal left of a chat leads even without PTY activity"
    );

    channel.cards = vec![chat, console];
    assert!(
        !app.agent_leads(&channel, chat),
        "a console terminal right of the chat does not lead it"
    );

    channel.cards = vec![console, chat];
    let set_continuity = |app: &mut Cagents, continuity: TerminalContinuity| {
        let durable = Arc::make_mut(&mut app.durable);
        let CardKind::Terminal(session) = &mut durable.cards[0].kind else {
            unreachable!();
        };
        session.continuity = continuity;
    };

    set_continuity(
        &mut app,
        TerminalContinuity::Exited {
            last_exit: super::super::terminal_exit(0, None),
        },
    );
    assert!(!app.agent_leads(&channel, chat));

    let recipe = match &app.durable.cards[0].kind {
        CardKind::Terminal(session) => session.launch.clone(),
        _ => unreachable!(),
    };
    set_continuity(
        &mut app,
        TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: Some(super::super::terminal_exit(0, None)),
        },
    );
    assert!(!app.agent_leads(&channel, chat));

    set_continuity(
        &mut app,
        TerminalContinuity::Failed {
            typed_error: crate::model::RuntimeError {
                code: "spawn".into(),
                message: "fixture".into(),
            },
            retryable: true,
        },
    );
    assert!(!app.agent_leads(&channel, chat));
}

#[test]
fn channel_context_menu_new_chat_and_new_terminal_open_channel_and_create_panes() {
    let (mut app, first, second, _) = channel_with_a_conversation();
    assert_eq!(app.durable.active_channel, Some(first));
    let before: HashSet<CardId> = app.durable.cards.iter().map(|card| card.id).collect();

    drop(app.update(Message::Sidebar(SidebarAction::NewChannelChat(second))));
    assert_eq!(app.durable.active_channel, Some(second));
    let chat_card = app
        .durable
        .cards
        .iter()
        .find(|card| !before.contains(&card.id))
        .expect("created chat card");
    assert!(matches!(chat_card.kind, CardKind::Chat(_)));

    let before_terminal: HashSet<CardId> = app.durable.cards.iter().map(|card| card.id).collect();
    drop(app.update(Message::Sidebar(SidebarAction::NewChannelTerminal(first))));
    assert_eq!(app.durable.active_channel, Some(first));
    let terminal_card = app
        .durable
        .cards
        .iter()
        .find(|card| !before_terminal.contains(&card.id))
        .expect("created terminal card");
    assert!(matches!(terminal_card.kind, CardKind::Terminal(_)));
}

/// Updating one channel chat's schedule via the incremental single-card fast
/// path preserves the midnight wakeup for another chat's per-chat usage limit.
#[test]
fn single_card_schedule_refresh_preserves_midnight_usage_wakeup() {
    use crate::agent::{Activity, ActivityState, Provider};
    use crate::chat::client::Wake;
    use crate::model::WorktreeId;
    use crate::sidebar::{SidebarFilter, SidebarWorktree};

    let midnight = || {
        let midnight = jiff::Zoned::now().tomorrow().unwrap().start_of_day();
        u64::try_from(midnight.unwrap().timestamp().as_millisecond()).unwrap()
    };
    let in_days = |days: u64| crate::chat::now_ms().unwrap() + days * 86_400_000;

    let mut app = super::super::tests::context_inspector_test_app(false);
    let limited_dir = std::path::PathBuf::from("/workspace/limited-project");
    let other_dir = std::path::PathBuf::from("/workspace/other-project");
    let limited_card =
        super::super::chat_ui::tests::live_chat_in(&mut app, Provider::Codex, &limited_dir, None);
    let other_card =
        super::super::chat_ui::tests::live_chat_in(&mut app, Provider::Codex, &other_dir, None);
    let other_target = super::super::chat_ui::Target {
        card: other_card,
        generation: app.card_state(other_card).unwrap().generation,
    };
    let other_handle = super::super::chat_ui::tests::chat_runtime(&app, other_card)
        .handle()
        .unwrap()
        .clone();

    let (limited_project, other_project) = (ProjectId::new(), ProjectId::new());
    app.sidebar_model.projects.push(SidebarProject::new(
        limited_project,
        RepositoryId::new(),
        "limited".into(),
        limited_dir.clone(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            limited_dir.clone(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    app.sidebar_model.projects.push(SidebarProject::new(
        other_project,
        RepositoryId::new(),
        "other".into(),
        other_dir.clone(),
        vec![SidebarWorktree::from_durable(
            WorktreeId::new(),
            other_dir.clone(),
            Some("main".into()),
        )],
        Vec::new(),
    ));
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.card_scopes.insert(limited_card, limited_dir);
        durable.card_scopes.insert(other_card, other_dir);
        durable.channels = vec![
            ProjectChannel {
                id: ChannelId::new(),
                project_id: limited_project,
                title: "Limited".into(),
                title_source: Default::default(),
                ordinal: 0,
                shared: false,
                cards: vec![limited_card],
                focused: Some(limited_card),
                checkout: None,
            },
            ProjectChannel {
                id: ChannelId::new(),
                project_id: other_project,
                title: "Other".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                cards: vec![other_card],
                focused: Some(other_card),
                checkout: None,
            },
        ];
    }
    drop(app.update(Message::Sidebar(SidebarAction::SetFilter(
        SidebarFilter::All,
    ))));
    app.observe_agent_activity_for_card(
        other_card,
        Some(Activity::new(Provider::Codex, ActivityState::Idle)),
    );
    drop(app.project_workspace(false));

    // Set a per-chat usage limit (no daemon `waiting_facts`) on `limited_card`,
    // which needs a midnight wakeup in `row_schedule_changes_at`.
    let before = midnight();
    super::super::chat_ui::tests::tell_usage_limit(&mut app, limited_card, in_days(3) / 1_000);
    drop(app.project_workspace(false));

    let due_at_midnight = |app: &Cagents| {
        let due = app.channel_ui.schedules_change_at().unwrap();
        assert!(
            due + 5_000 > before && due <= midnight(),
            "{due} isn't the midnight after {before}"
        );
    };
    due_at_midnight(&app);

    // Directly exercise `try_refresh_sidebar_status_for_cards` (so the debug
    // projection oracle does not mask a stale `row_schedule_changes_at` after
    // `update` returns) for both setting and clearing a far-future schedule on
    // `other_card`.
    let now = crate::chat::now_ms().unwrap();
    let far_wakeup = crate::chat::Schedule {
        wakeup: Some(crate::chat::Wakeup {
            at: in_days(5),
            ..Default::default()
        }),
        ..Default::default()
    };
    for schedule in [far_wakeup.clone(), crate::chat::Schedule::default()] {
        assert!(app.sidebar_state.set_card_schedule(other_card, schedule));
        assert!(app.try_refresh_sidebar_status_for_cards(&[other_card], now));
        due_at_midnight(&app);
    }

    // Also verify the full `Wake::Schedule` update path takes the incremental
    // fast path and preserves the midnight wakeup.
    let mut generation = 1_u64 << 40;
    for schedule in [far_wakeup, crate::chat::Schedule::default()] {
        generation += 1;
        assert!(other_handle.observe_schedule_for_test(generation, schedule));
        let before_inc = super::super::terminal_output_tests::incremental_sidebar_refreshes();
        drop(
            app.update(Message::ChatUi(super::super::chat_ui::Action::Wake(
                other_target,
                Wake::Schedule,
            ))),
        );
        assert_eq!(
            super::super::terminal_output_tests::incremental_sidebar_refreshes(),
            before_inc + 1,
            "single-card schedule update must take the incremental fast path"
        );
        due_at_midnight(&app);
    }
}
