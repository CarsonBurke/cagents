use super::*;
use crate::model::{BrowserId, BrowserRestoreFidelity, ProjectChannel};
use crate::repository::WorktreeCreationOutcome;

/// A submodule keeps its Git directory inside the superproject's, which
/// is never where its panes should start: its main checkout is the row
/// `git worktree list` names first. A Git directory named `.git` still
/// finds its checkout beside it, wherever that row is listed.
#[test]
fn a_main_checkout_is_never_a_git_directory_kept_elsewhere() {
    let row = |path: &str| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None);
    let project = |repository: &str, rows: Vec<SidebarWorktree>| {
        SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "repo".into(),
            repository.into(),
            rows,
            Vec::new(),
        )
    };
    let submodule = project(
        "/super/.git/modules/sub",
        vec![row("/super/sub"), row("/super/sub-feature")],
    );
    assert_eq!(project_main_checkout(&submodule), Path::new("/super/sub"));
    let ordinary = project("/repo/.git", vec![row("/repo-feature"), row("/repo")]);
    assert_eq!(project_main_checkout(&ordinary), Path::new("/repo"));
}

thread_local! {
    /// How many cards this thread has searched every channel for.
    pub(super) static CHANNEL_SEARCHES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Showing a worktree asks of every pane whether it is in a channel and
/// which worktree it belongs to. It answers from one set of channel
/// members and one root index, never by searching every channel for
/// each pane, which made a switch cost panes times channel members.
#[test]
fn showing_a_worktree_never_searches_the_channels_for_each_pane() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
    let project_id = app.sidebar_model.projects[0].id;
    let mut cards = Vec::new();
    for index in 0..48 {
        cards.push(terminal(if index % 2 == 0 {
            "/repo"
        } else {
            "/repo/worktree"
        }));
    }
    let channels = cards
        .chunks(8)
        .take(3)
        .map(|chunk| ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards: chunk[..4].iter().map(|card| card.id).collect(),
            focused: None,
            checkout: None,
        })
        .collect::<Vec<_>>();
    let card_count = cards.len();
    app.durable = Arc::new(WorkspaceState {
        cards: cards.into(),
        active_worktree: Some("/repo".into()),
        channels,
        ..WorkspaceState::default()
    });
    let _ = app.restore_worktree_scope();

    CHANNEL_SEARCHES.set(0);
    // Each worktree has a terminal of its own, so none gains a default
    // pane: entering one, and showing the one already shown.
    let (shown, _) = app.select_worktree_checked("/repo/worktree".into(), true);
    assert!(shown);
    let (shown, _) = app.select_worktree_checked("/repo/worktree".into(), true);
    assert!(shown);
    let (shown, _) = app.navigate_to_worktree_checked("/repo".into(), true);
    assert!(shown);
    assert_eq!(CHANNEL_SEARCHES.get(), 0);
    assert_eq!(app.durable.cards.len(), card_count);
    assert_eq!(app.active_workspace.as_deref(), Some(Path::new("/repo")));
    // Of the twenty-four terminals in /repo, the channels hold six.
    assert_eq!(app.workspace.order().count(), 18);
}

#[test]
fn selected_worktrees_and_channels_never_mix_unrelated_panes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
    let project = terminal("/repo");
    let worktree = terminal("/repo/worktree");
    let home = terminal("/home/user");
    let loose = terminal("/tmp");
    let companion = terminal("/tmp");
    let channeled = terminal("/home/user");
    let channel = ChannelId::new();
    app.durable = Arc::new(WorkspaceState {
        cards: vec![
            project.clone(),
            worktree.clone(),
            home.clone(),
            loose.clone(),
            companion.clone(),
            channeled.clone(),
        ]
        .into(),
        active_worktree: Some("/repo".into()),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: app.sidebar_model.projects[0].id,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![channeled.id],
            focused: Some(channeled.id),
            checkout: None,
        }],
        ..WorkspaceState::default()
    });
    let _ = app.restore_worktree_scope();
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![project.id]);
    let _ = app.select_worktree("/repo/worktree".into(), false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![worktree.id]);
    let _ = app.select_channel(channel);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![channeled.id]
    );
    let _ = app.select_worktree("/tmp".into(), false);
    assert_eq!(app.durable.active_channel, None);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![loose.id, companion.id]
    );
    assert_eq!(
        app.terminal_directory(),
        Some(PathBuf::from("/tmp").canonicalize().unwrap())
    );
    let _ = app.select_worktree("/home/user".into(), false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![home.id]);
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![project.id]);
    assert_eq!(app.durable.cards.len(), 6);
}
#[test]
fn same_directory_channels_restore_focus_without_entering_main_panes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo"]);
    app.sidebar_model.projects[0].repository = "/repo/.git".into();
    let project_id = app.sidebar_model.projects[0].id;
    let main = terminal("/repo");
    let first = terminal("/repo");
    let focused = terminal("/repo");
    let second = terminal("/repo");
    let a = ChannelId::new();
    let b = ChannelId::new();
    app.durable = Arc::new(WorkspaceState {
        cards: vec![main.clone(), first.clone(), focused.clone(), second.clone()].into(),
        focused: Some(focused.id),
        active_worktree: Some("/repo".into()),
        active_channel: Some(a),
        channels: vec![
            ProjectChannel {
                title_source: Default::default(),
                id: a,
                project_id,
                title: "A".into(),
                ordinal: 0,
                shared: false,
                cards: vec![first.id, focused.id],
                focused: Some(focused.id),
                checkout: None,
            },
            ProjectChannel {
                title_source: Default::default(),
                id: b,
                project_id,
                title: "B".into(),
                ordinal: 0,
                shared: false,
                cards: vec![second.id],
                focused: Some(second.id),
                checkout: None,
            },
        ],
        ..WorkspaceState::default()
    });
    let _ = app.restore_worktree_scope();
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![first.id, focused.id]
    );
    assert_eq!(app.workspace.focused(), Some(focused.id));
    assert_eq!(app.terminal_directory(), Some(PathBuf::from("/repo")));
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(app.durable.active_channel, None);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![main.id]);
    let _ = app.select_channel(b);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![second.id]);
    let _ = app.select_channel(a);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![first.id, focused.id]
    );
    assert_eq!(app.workspace.focused(), Some(focused.id));
    assert_eq!(
        app.durable
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        vec![main.id, first.id, focused.id, second.id]
    );
}

/// With focus following the mouse, the pointer crosses other panes on its
/// way to the sidebar. Coming back to the channel, then or after a
/// restart, lands on the pane last chosen there, not the last crossed.
#[test]
fn returning_to_a_channel_lands_on_its_chosen_pane_not_the_last_hovered() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.settings.focus_follows_mouse = true;
    register_worktrees(&mut app, &["/repo"]);
    let project_id = app.sidebar_model.projects[0].id;
    let [left, chosen, crossed, other] = std::array::from_fn(|_| terminal("/repo"));
    let (a, b) = (ChannelId::new(), ChannelId::new());
    let channel = |id, title: &str, cards: Vec<CardId>| ProjectChannel {
        title_source: Default::default(),
        id,
        project_id,
        title: title.into(),
        ordinal: 0,
        shared: false,
        focused: cards.first().copied(),
        cards,
        checkout: None,
    };
    app.durable = Arc::new(WorkspaceState {
        cards: vec![left.clone(), chosen.clone(), crossed.clone(), other.clone()].into(),
        active_channel: Some(a),
        channels: vec![
            channel(a, "A", vec![left.id, chosen.id, crossed.id]),
            channel(b, "B", vec![other.id]),
        ],
        ..WorkspaceState::default()
    });
    // The first two panes show, the second only in part.
    app.workspace.resize_viewport(1_000.0);
    let _ = app.restore_worktree_scope();
    assert_eq!(app.workspace.focused(), Some(left.id));
    let viewport = |app: &mut Cagents, event| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event,
        }));
    };
    viewport(
        &mut app,
        WorkspaceViewportEvent::PointerFocused {
            card: chosen.id,
            primary: true,
        },
    );
    assert_eq!(app.workspace.focused(), Some(chosen.id));
    // On the way to the sidebar the pointer crosses a pane, which takes
    // the focus without being chosen.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
    assert_eq!(app.workspace.focused(), Some(crossed.id));

    // Choosing the channel already open goes back to the chosen pane.
    let _ = app.handle_channel_ui(channel_ui::Action::Open(a));
    assert_eq!(app.workspace.focused(), Some(chosen.id));

    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
    assert_eq!(app.workspace.focused(), Some(crossed.id));
    let _ = app.handle_channel_ui(channel_ui::Action::Open(b));
    assert_eq!(app.workspace.focused(), Some(other.id));
    let _ = app.handle_channel_ui(channel_ui::Action::Open(a));
    assert_eq!(app.workspace.focused(), Some(chosen.id));

    // The memory is saved with the window and survives a restart, even
    // when the channel was left showing a pane the pointer only crossed.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
    assert_eq!(app.workspace.focused(), Some(crossed.id));
    app.snapshot_workspace_scope();
    let saved = serde_json::to_string(&*app.durable).unwrap();
    let mut restarted = super::super::tests::context_inspector_test_app(false);
    restarted.sidebar_model = app.sidebar_model.clone();
    restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
    let _ = restarted.restore_worktree_scope();
    assert_eq!(restarted.durable.active_channel, Some(a));
    assert_eq!(restarted.workspace.focused(), Some(chosen.id));

    // A chosen pane scrolled out of sight gives way to the focused one,
    // which the strip's restored scroll position shows.
    viewport(
        &mut app,
        WorkspaceViewportEvent::PointerFocused {
            card: left.id,
            primary: true,
        },
    );
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(chosen.id));
    assert_eq!(app.remembered_focus(), Some(left.id));
    let _ = app.workspace.native_scroll(800.0, 1_000.0);
    assert_eq!(app.remembered_focus(), Some(chosen.id));
    // So does one that is closing.
    let _ = app.workspace.native_scroll(0.0, 1_000.0);
    assert_eq!(app.remembered_focus(), Some(left.id));
    Arc::make_mut(&mut app.durable).cards[0].existence = Existence::Closing {
        operation_id: crate::model::OperationId::new(),
    };
    assert_eq!(app.remembered_focus(), Some(chosen.id));
}

/// A channel's row stands for its conversation: choosing it while a shell or
/// a sign-in is in front of the chat goes to the chat, and leaves a reader in
/// another conversation where they are.
#[test]
fn a_channels_row_goes_to_its_chat_from_a_pane_beside_it() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo"]);
    let project_id = app.sidebar_model.projects[0].id;
    let running = |program: &str, arguments: &[&str]| {
        let mut card = terminal("/repo");
        let CardKind::Terminal(session) = &mut card.kind else {
            unreachable!()
        };
        session.launch.program = program.into();
        session.launch.arguments = arguments.iter().map(|part| (*part).into()).collect();
        card
    };
    let shell = terminal("/repo");
    let agent = running("claude", &[]);
    let sign_in = running("claude", &["auth", "login"]);
    let converse = || {
        let mut chat = terminal("/repo");
        let CardKind::Terminal(source) = chat.kind else {
            unreachable!()
        };
        chat.kind = CardKind::Chat(crate::chat::Session {
            native_continuity: Default::default(),
            owned_codex_listener: None,
            id: source.id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Omp,
                recipe: source.launch.clone(),
                session_id: None,
                draft_model: None,
            },
            proof: None,
            terminal: Some(Box::new(source)),
        });
        chat
    };
    let (chat, second) = (converse(), converse());
    let elsewhere = terminal("/repo");
    let (a, b) = (ChannelId::new(), ChannelId::new());
    let channel = |id, title: &str, cards: Vec<CardId>| ProjectChannel {
        title_source: Default::default(),
        id,
        project_id,
        title: title.into(),
        ordinal: 0,
        shared: false,
        focused: cards.first().copied(),
        cards,
        checkout: None,
    };
    app.durable = Arc::new(WorkspaceState {
        cards: vec![
            chat.clone(),
            second.clone(),
            shell.clone(),
            agent.clone(),
            sign_in.clone(),
            elsewhere.clone(),
        ]
        .into(),
        active_channel: Some(a),
        channels: vec![
            channel(
                a,
                "A",
                vec![chat.id, second.id, shell.id, agent.id, sign_in.id],
            ),
            channel(b, "B", vec![elsewhere.id]),
        ],
        ..WorkspaceState::default()
    });
    app.workspace.resize_viewport(4_000.0);
    let _ = app.restore_worktree_scope();
    drop(app.choose_workspace_card(chat.id));
    let open = |app: &mut Cagents, front, id| {
        drop(app.choose_workspace_card(front));
        assert_eq!(app.workspace.focused(), Some(front));
        drop(app.handle_channel_ui(channel_ui::Action::Open(id)));
        app.workspace.focused()
    };
    assert_eq!(open(&mut app, shell.id, a), Some(chat.id));
    assert_eq!(open(&mut app, sign_in.id, a), Some(chat.id));
    assert_eq!(open(&mut app, agent.id, a), Some(agent.id));
    // The conversation they came from, not the channel's first.
    drop(app.choose_workspace_card(second.id));
    assert_eq!(open(&mut app, shell.id, a), Some(second.id));

    // From another channel, the pane last chosen comes back, unless it was
    // only a sign-in that has ended.
    for (front, back, ended) in [
        (shell.id, shell.id, false),
        (sign_in.id, sign_in.id, false),
        (sign_in.id, chat.id, true),
    ] {
        if ended {
            app.retire_ended_terminal(front, 0, None, false);
        }
        assert_eq!(open(&mut app, front, b), Some(elsewhere.id));
        drop(app.handle_channel_ui(channel_ui::Action::Open(a)));
        assert_eq!(app.workspace.focused(), Some(back));
    }
}

/// A pane the pointer stops on to read is remembered as one chosen is,
/// while one it only crosses on the way out is not. Workspace home keeps
/// no channel or worktree record, so the window's saved focus is what it
/// comes back to after a restart, and that follows the same rule.
#[test]
fn home_and_rested_panes_are_remembered_and_crossed_panes_are_not() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.settings.focus_follows_mouse = true;
    let [chosen, read, crossed, parked] = std::array::from_fn(|_| terminal("/scratch"));
    app.durable = Arc::new(WorkspaceState {
        cards: vec![
            chosen.clone(),
            read.clone(),
            crossed.clone(),
            parked.clone(),
        ]
        .into(),
        focused: Some(chosen.id),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    // The first two panes show, the second only in part.
    app.workspace.resize_viewport(1_000.0);
    assert_eq!(app.active_workspace, None);
    let viewport = |app: &mut Cagents, event| {
        drop(app.update(Message::Viewport {
            generation: app.workspace_view_generation,
            event,
        }));
    };
    viewport(
        &mut app,
        WorkspaceViewportEvent::PointerFocused {
            card: chosen.id,
            primary: true,
        },
    );
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
    assert_eq!(app.workspace.focused(), Some(crossed.id));
    assert_eq!(app.durable.focused, Some(crossed.id));
    let saved = app.persistent_workspace();
    assert_eq!(saved.focused, Some(chosen.id));

    let saved = serde_json::to_string(&*saved).unwrap();
    let mut restarted = super::super::tests::context_inspector_test_app(false);
    restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
    let _ = restarted.restore_workspace_scope(true, None);
    assert_eq!(restarted.active_workspace, None);
    assert_eq!(restarted.workspace.focused(), Some(chosen.id));

    // Passing over a pane does not make it the one to come back to;
    // stopping on it does.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(read.id));
    assert_eq!(app.remembered_focus(), Some(chosen.id));
    assert_eq!(app.rest_wanted(), Some(read.id));
    viewport(&mut app, WorkspaceViewportEvent::PointerRested(read.id));
    assert_eq!(app.remembered_focus(), Some(read.id));
    assert_eq!(app.rest_wanted(), None, "a pane is rested on once");
    // Nor does a rest reported for a pane the pointer has since left.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(crossed.id));
    viewport(&mut app, WorkspaceViewportEvent::PointerRested(read.id));
    assert_eq!(app.workspace.focused(), Some(crossed.id));
    assert_eq!(app.remembered_focus(), Some(read.id));
    assert_eq!(app.persistent_workspace().focused, Some(read.id));
    // A rest remembers the pane without choosing it: news there stays
    // unread, and new panes still open beside the pane last clicked.
    assert_eq!(app.placement_anchor(), Some(chosen.id));

    // Parking the pointer on a pane while typing elsewhere, such as in
    // sidebar search, is not stopping there to read it.
    viewport(&mut app, WorkspaceViewportEvent::PointerEntered(parked.id));
    drop(app.update(Message::HoverKeyboardHeldOutside(parked.id)));
    assert_eq!(app.rest_wanted(), None);
    viewport(&mut app, WorkspaceViewportEvent::PointerRested(parked.id));
    assert_eq!(app.workspace.focused(), Some(parked.id));
    assert_eq!(app.remembered_focus(), Some(read.id));
}

#[test]
fn closing_last_channel_card_keeps_empty_scope_available_for_new_cards() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo"]);
    let project_id = app.sidebar_model.projects[0].id;
    let id = ChannelId::new();
    let closed = terminal("/repo");
    let main = terminal("/repo");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![main.clone(), closed.clone()].into(),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id,
            project_id,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![closed.id],
            focused: Some(closed.id),
            checkout: None,
        }],
        ..WorkspaceState::default()
    });
    let _ = app.select_channel(id);
    Arc::make_mut(&mut app.durable).cards[1].existence = Existence::Closing {
        operation_id: crate::model::OperationId::new(),
    };
    let _ = app.select_channel(id);
    app.snapshot_workspace_scope();
    assert_eq!(app.durable.active_channel, Some(id));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        Vec::<CardId>::new()
    );
    assert_eq!(app.durable.channels[0].focused, None);
    assert!(app.durable.channels[0].cards.is_empty());
    let replacement = terminal("/repo");
    Arc::make_mut(&mut app.durable)
        .cards
        .push(replacement.clone());
    app.register_channel_card(replacement.id);
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![main.id]);
    let _ = app.select_channel(id);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![replacement.id]
    );
    assert_eq!(app.workspace.focused(), Some(replacement.id));
}

fn repository(path: &str) -> CardState {
    CardState {
        id: CardId::new(),
        generation: 0,
        title: path.into(),
        width_fraction: 0.7,
        existence: Existence::Open,
        kind: CardKind::Repository(RepositoryView {
            selected_file: None,
            project: ProjectId::new(),
            repository: path.into(),
            worktree: path.into(),
            reveal: None,
        }),
    }
}

fn terminal(path: &str) -> CardState {
    let mut card = repository(path);
    let launch = LaunchRecipe {
        unset_environment: Default::default(),
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: path.into(),
        environment: Default::default(),
    };
    card.kind = CardKind::Terminal(TerminalSession {
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        id: TerminalId::new(),
        launch: launch.clone(),
        transcript_path: None,
        resume_hint: None,
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe: launch,
            last_exit: None,
        },
    });
    card
}

/// The sidebar mutes a worktree row exactly while nothing is open there,
/// so the derivation has to follow panes as they open and close, count a
/// pane launched deeper inside the worktree, and leave channel cards to
/// nobody's worktree.
#[test]
fn worktree_rows_know_whether_they_hold_an_open_pane() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo", "/repo/worktree", "/repo/idle"]);
    let project_id = app.sidebar_model.projects[0].id;
    let row = |app: &Cagents, path: &str| {
        app.sidebar_model.projects[0]
            .worktrees
            .iter()
            .find(|worktree| worktree.path == Path::new(path))
            .expect("registered worktree")
            .id
    };
    let has_panes = |app: &Cagents, path: &str| {
        app.sidebar_state
            .worktree_has_panes(project_id, row(app, path))
    };
    let root = repository("/repo");
    let nested = terminal("/repo/worktree/src");
    let channeled = terminal("/repo/idle");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![root.clone(), nested.clone(), channeled.clone()].into(),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![channeled.id],
            focused: Some(channeled.id),
            checkout: None,
        }],
        ..WorkspaceState::default()
    });

    drop(app.refresh_sidebar_worktree_panes());
    assert!(has_panes(&app, "/repo"));
    assert!(has_panes(&app, "/repo/worktree"), "a nested launch counts");
    assert!(
        !has_panes(&app, "/repo/idle"),
        "a channel's card belongs to no worktree"
    );

    let durable = Arc::make_mut(&mut app.durable);
    durable.cards[1].existence = super::super::project_ui::removed_existence("closed");
    durable.cards[0].existence = Existence::Closing {
        operation_id: crate::model::OperationId::new(),
    };
    drop(app.refresh_sidebar_worktree_panes());
    assert!(!has_panes(&app, "/repo"), "a closing pane is already gone");
    assert!(!has_panes(&app, "/repo/worktree"));

    Arc::make_mut(&mut app.durable)
        .cards
        .push(terminal("/repo/idle"));
    drop(app.refresh_sidebar_worktree_panes());
    assert!(has_panes(&app, "/repo/idle"), "a newly opened pane counts");
}

/// The derivation is only as live as the update that runs it: closing a
/// pane through the ordinary message path has to mute its row.
#[test]
fn closing_the_last_pane_through_update_mutes_its_worktree() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo"]);
    let project_id = app.sidebar_model.projects[0].id;
    let worktree = app.sidebar_model.projects[0].worktrees[0].id;
    let shell = terminal("/repo");
    let id = shell.id;
    app.durable = Arc::new(WorkspaceState {
        cards: vec![shell].into(),
        ..WorkspaceState::default()
    });
    // Any message that reaches the end of `update` derives the rows.
    let _ = app.update(Message::CancelTerminalClose);
    assert!(app.sidebar_state.worktree_has_panes(project_id, worktree));

    app.workspace
        .add_card(
            WorkspaceCard::new(id, "Shell", CardWidth::Fraction(0.5)).unwrap(),
            0,
            true,
        )
        .unwrap();
    let _ = app.update(Message::CloseCard(id));
    let _ = app.update(Message::CommitClose(id));
    assert!(
        !app.durable
            .cards
            .iter()
            .any(|card| card.id == id && card.existence.is_open())
    );
    assert!(!app.sidebar_state.worktree_has_panes(project_id, worktree));
}

#[test]
fn the_settings_pane_follows_the_user_between_worktrees_and_channels() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo", "/repo/worktree"]);
    let main = terminal("/repo");
    let nested = terminal("/repo/worktree");
    let channeled = terminal("/home/user");
    let channel = ChannelId::new();
    app.durable = Arc::new(WorkspaceState {
        cards: vec![main.clone(), nested.clone(), channeled.clone()].into(),
        active_worktree: Some("/repo".into()),
        channels: vec![ProjectChannel {
            title_source: Default::default(),
            id: channel,
            project_id: app.sidebar_model.projects[0].id,
            title: "Channel".into(),
            ordinal: 0,
            shared: false,
            cards: vec![channeled.id],
            focused: Some(channeled.id),
            checkout: None,
        }],
        ..WorkspaceState::default()
    });
    let _ = app.restore_worktree_scope();
    let order = |app: &Cagents| app.workspace.order().collect::<Vec<_>>();
    let in_channel = |app: &Cagents, card: CardId| app.durable.channels[0].cards.contains(&card);

    // Opened from a worktree, it is nobody's worktree, like a browser.
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let pane = app.utility_card(&CardKind::Settings).unwrap();
    assert_eq!(order(&app), [main.id, pane]);
    // It was filed beside the pane focused when it opened, which puts it
    // ahead of the nested worktree's panes in the shared order.
    let _ = app.select_worktree("/repo/worktree".into(), false);
    assert_eq!(order(&app), [pane, nested.id]);

    // A channel shows only its own cards, so asking for settings there
    // brings the one pane in rather than leaving the channel.
    let _ = app.select_channel(channel);
    assert_eq!(order(&app), [channeled.id]);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_eq!(app.durable.active_channel, Some(channel));
    assert_eq!(order(&app), [channeled.id, pane]);
    assert_eq!(app.workspace.focused(), Some(pane));
    assert!(in_channel(&app, pane));
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(order(&app), [main.id]);

    // And back out again, still the same single pane.
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_eq!(order(&app), [main.id, pane]);
    assert!(!in_channel(&app, pane));
    assert_eq!(
        app.durable
            .cards
            .iter()
            .filter(|card| card.kind == CardKind::Settings)
            .count(),
        1
    );
    let _ = app.select_channel(channel);
    assert_eq!(order(&app), [channeled.id]);
    assert_eq!(
        app.durable.channels[0].focused,
        Some(channeled.id),
        "the channel keeps a focus it still holds"
    );

    // Opened in a channel holding nothing else and closed again, it
    // leaves the channel as it found it rather than deleting it.
    let empty = ChannelId::new();
    Arc::make_mut(&mut app.durable)
        .channels
        .push(ProjectChannel {
            title_source: Default::default(),
            id: empty,
            project_id: app.sidebar_model.projects[0].id,
            title: "Empty".into(),
            ordinal: 1,
            shared: true,
            cards: Vec::new(),
            focused: None,
            checkout: None,
        });
    let _ = app.select_channel(empty);
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    assert_eq!(order(&app), [pane]);
    let _ = app.request_card_removal(pane);
    let _ = app.update(Message::CommitClose(pane));
    assert!(app.utility_card(&CardKind::Settings).is_none());
    assert!(
        app.durable
            .channels
            .iter()
            .any(|channel| channel.id == empty)
    );
    assert_eq!(app.durable.active_channel, Some(empty));

    // Visiting a channel that is deleted while the user is elsewhere, it
    // returns to the worktree strip on screen at once.
    let _ = app.update(Message::Sidebar(SidebarAction::OpenSettings));
    let pane = app.utility_card(&CardKind::Settings).unwrap();
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(order(&app), [main.id]);
    let _ = app.handle_channel_ui(super::super::channel_ui::Action::Delete(empty));
    assert!(
        !app.durable
            .channels
            .iter()
            .any(|channel| channel.id == empty)
    );
    assert!(order(&app).contains(&pane));
}

fn register_worktrees(app: &mut Cagents, paths: &[&str]) {
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        paths[0].into(),
        paths
            .iter()
            .map(|path| {
                SidebarWorktree::new(
                    crate::model::WorktreeId::new(),
                    (*path).into(),
                    None,
                    false,
                    false,
                    None,
                    None,
                    None,
                )
            })
            .collect(),
        Vec::new(),
    )];
}

fn acknowledge_empty_default_scope(app: &mut Cagents) {
    let directory = app.active_workspace.clone().unwrap();
    let scope = app.default_pane_scope(&directory).unwrap();
    if app.workspace_model.identity == crate::workspace_model::NO_REGISTRY {
        app.workspace_model.identity = uuid::Uuid::new_v4();
    }
    app.workspace_model.views = vec![crate::workspace_model::views::View::empty(scope.clone())];
    app.acknowledge_view_edit(scope, None);
    drop(app.reconcile_shared_views());
}

#[test]
fn default_pane_is_recreated_when_its_empty_scope_is_restored() {
    for channel in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        register_worktrees(&mut app, &["/repo"]);
        if channel {
            let project = app.sidebar_model.projects[0].id;
            let _ = app.handle_channel_ui(channel_ui::Action::Create(project));
        } else {
            let _ = app.select_worktree("/repo".into(), true);
            acknowledge_empty_default_scope(&mut app);
        }
        let previous = app.workspace.focused().unwrap();
        let saved = app.persistent_workspace();
        assert!(!saved.cards.iter().any(|card| card.id == previous));
        assert!(
            !saved
                .channels
                .iter()
                .any(|channel| channel.cards.contains(&previous))
        );
        let mut restored = super::super::tests::context_inspector_test_app(false);
        restored.sidebar_model = app.sidebar_model.clone();
        restored.durable = saved;
        let _ = restored.restore_worktree_scope();
        let _ = restored.initialize_runtimes();
        let _ = restored.ensure_default_pane();
        assert!(restored.workspace.cards().is_empty());
        acknowledge_empty_default_scope(&mut restored);
        let fresh = restored.workspace.focused().unwrap();
        assert_ne!(fresh, previous);
        assert!(matches!(
            restored.card_state(fresh).unwrap().kind,
            CardKind::Chat(_)
        ));
        assert_eq!(restored.durable.active_channel.is_some(), channel);
    }
}

#[test]
fn default_pane_survives_discovery_promoting_its_directory() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let _ = app.select_worktree("/repo/src".into(), true);
    let card = app.workspace.focused().unwrap();
    register_worktrees(&mut app, &["/repo"]);
    let _ = app.select_worktree("/repo".into(), true);
    assert_eq!(app.workspace.focused(), Some(card));
    assert!(app.card_state(card).unwrap().existence.is_open());
}

#[test]
fn default_panes_for_channels_and_worktrees_are_independent() {
    for (worktree, channel) in [
        (
            settings::DefaultPane::NativeChat,
            settings::DefaultPane::Terminal,
        ),
        (
            settings::DefaultPane::Terminal,
            settings::DefaultPane::NativeChat,
        ),
    ] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        // These selection checks run after the shared registry has hydrated.
        app.workspace_model.identity = uuid::Uuid::new_v4();
        register_worktrees(&mut app, &["/repo"]);
        app.settings.default_worktree_pane = worktree;
        app.settings.default_channel_pane = channel;
        let project = app.sidebar_model.projects[0].id;
        let _ = app.handle_channel_ui(channel_ui::Action::Create(project));
        let channel_id = app.durable.active_channel.unwrap();
        let channel_card = app.workspace.focused().unwrap();
        app.shared_views.initialize(
            crate::workspace_model::views::Scope::Channel(channel_id),
            Vec::new(),
        );
        assert_eq!(
            matches!(
                app.card_state(channel_card).unwrap().kind,
                CardKind::Chat(_)
            ),
            channel == settings::DefaultPane::NativeChat
        );
        let _ = app.select_worktree("/repo".into(), true);
        acknowledge_empty_default_scope(&mut app);
        let worktree_card = app.workspace.focused().unwrap();
        assert_ne!(worktree_card, channel_card);
        assert_eq!(
            matches!(
                app.card_state(worktree_card).unwrap().kind,
                CardKind::Chat(_)
            ),
            worktree == settings::DefaultPane::NativeChat
        );
        let _ = app.handle_channel_ui(channel_ui::Action::Open(channel_id));
        let reopened = app.workspace.focused().unwrap();
        assert_eq!(
            matches!(app.card_state(reopened).unwrap().kind, CardKind::Chat(_)),
            channel == settings::DefaultPane::NativeChat
        );
        if channel == settings::DefaultPane::NativeChat {
            assert!(app.card_state(channel_card).is_none());
            assert_ne!(reopened, channel_card);
        } else {
            assert_eq!(reopened, channel_card);
        }
        assert_eq!(
            app.durable.channels.len(),
            1,
            "leaving an unused pane keeps its channel"
        );
    }
}

#[test]
fn chat_owns_nested_scope_and_prevents_duplicate_terminal_creation() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo", "/repo/nested", "/other"]);
    let mut card = terminal("/repo/nested/src");
    let CardKind::Terminal(source) = card.kind else {
        unreachable!()
    };
    card.kind = CardKind::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: source.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Omp,
            recipe: source.launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: Some(Box::new(source)),
    });
    app.durable = Arc::new(WorkspaceState {
        cards: vec![card.clone()].into(),
        ..WorkspaceState::default()
    });
    let _ = app.select_worktree("/repo/nested".into(), true);
    assert_eq!(app.durable.cards.len(), 1);
    assert_eq!(app.workspace.focused(), Some(card.id));
    assert!(app.workspace.order().any(|id| id == card.id));
    let _ = app.select_worktree("/repo".into(), false);
    assert!(!app.workspace.order().any(|id| id == card.id));
    let _ = app.select_worktree("/repo/nested".into(), true);
    assert_eq!(app.durable.cards.len(), 1);
    assert_eq!(app.workspace.focused(), Some(card.id));
}

#[test]
fn switched_strip_accepts_scroll_operations_after_native_tree_diff() {
    use cosmic::iced::advanced::widget::{Operation, Tree};
    use cosmic::iced::advanced::{Layout, layout, renderer::Headless, widget::operation};
    use cosmic::iced::{Rectangle, Size, Vector};
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(cosmic::Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let a = terminal("/a");
    let b = terminal("/b");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a, b].into(),
        ..WorkspaceState::default()
    });
    let mut workspace = Workspace::default();
    workspace.resize_viewport(300.0);
    for index in 0..3 {
        workspace
            .add_card(
                WorkspaceCard::new(
                    CardId::new(),
                    format!("Pane {index}"),
                    crate::workspace::CardWidth::Fixed(500.0),
                )
                .unwrap(),
                index,
                false,
            )
            .unwrap();
    }
    let shortcuts = app.settings.keyboard_shortcuts.clone();
    let make = |id| -> Element<'_, ()> {
        workspace_widget::view(
            &workspace,
            &shortcuts,
            workspace_widget::FocusedPane::Other,
            true,
            &crate::input_trace::InputTrace::default(),
            300.0,
            id,
            |_| {
                workspace_widget::CardElement::Live(
                    iced::widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .into(),
                )
            },
            workspace_widget::card_widget_id,
            workspace_widget::Events {
                viewport: |_| (),
                reads_on_scroll: |_| false,
                rests_on: None,
                withheld: workspace_widget::ShortcutSet::EMPTY,
                keeps: |_| false,
            },
        )
    };
    let _ = app.select_worktree("/a".into(), false);
    let mut element = make(app.workspace_scroll_id.clone());
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(300.0, 100.0));
    element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let _ = app.select_worktree("/b".into(), false);
    cosmic::iced::advanced::widget::tree::NAMED
        .with(|cache| *cache.borrow_mut() = tree.take_all_named());
    element = make(app.workspace_scroll_id.clone());
    tree.diff(&mut element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::scrollable::scroll_to::<()>(
            app.workspace_scroll_id.clone(),
            operation::scrollable::AbsoluteOffset {
                x: Some(240.0),
                y: None,
            },
        ),
    );
    #[derive(Default)]
    struct Offset(f32);
    impl Operation for Offset {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            _: Option<&widget::Id>,
            _: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            self.0 = translation.x;
        }
    }
    let mut offset = Offset::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut offset);
    assert_eq!(offset.0, 240.0);
    cosmic::iced::advanced::widget::tree::NAMED.with(|cache| cache.borrow_mut().clear());
}

#[test]
fn switching_strips_restores_exact_scroll_and_ignores_stale_native_feedback() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let a = [terminal("/a"), terminal("/a/src"), terminal("/a")];
    let b = terminal("/b");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a[0].clone(), b.clone(), a[1].clone(), a[2].clone()].into(),
        focused: Some(a[2].id),
        ..WorkspaceState::default()
    });
    app.workspace.resize_viewport(1_000.0);
    let _ = app.restore_worktree_scope();
    app.workspace.native_scroll(237.5, 1_000.0);
    let a_generation = app.workspace_view_generation;

    let _ = app.select_worktree("/b".into(), true);
    let b_generation = app.workspace_view_generation;
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![b.id]);
    assert_eq!(app.workspace.camera().offset(), 0.0);
    assert!(
        a.iter()
            .all(|card| app.exposure(card.id) == Exposure::Offscreen)
    );
    let _ = app.update(Message::Viewport {
        generation: a_generation,
        event: WorkspaceViewportEvent::Resized(400.0),
    });
    assert_eq!(app.workspace.viewport_width(), 1_000.0);

    let _ = app.select_worktree("/a".into(), true);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        a.iter().map(|card| card.id).collect::<Vec<_>>()
    );
    assert_eq!(app.workspace.focused(), Some(a[2].id));
    assert_eq!(app.workspace.camera().offset(), 237.5);
    for generation in [a_generation, b_generation] {
        let _ = app.update(Message::Viewport {
            generation,
            event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
                offset: 0.0,
                width: 1_000.0,
                user_input: true,
            }),
        });
    }
    assert_eq!(app.workspace.camera().offset(), 237.5);
    let _ = app.select_worktree("/a/src".into(), true);
    assert_eq!(app.workspace.camera().offset(), 237.5);
    assert_eq!(app.workspace.focused(), Some(a[2].id));
    assert_eq!(app.durable.cards.len(), 4);
    assert!(
        app.durable
            .cards
            .iter()
            .all(|card| card.existence.is_open())
    );

    let generation = app.workspace_view_generation;
    let _ = app.update(Message::Viewport {
        generation,
        event: WorkspaceViewportEvent::Scrolled(workspace_widget::ViewportSample {
            offset: 319.0,
            width: 1_000.0,
            user_input: true,
        }),
    });
    assert_eq!(app.workspace.camera().offset(), 319.0);
}

#[test]
fn registering_legacy_directories_rescopes_the_current_strip_without_losing_position() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let a = [terminal("/a/src"), terminal("/a/src"), terminal("/a/src")];
    let b = terminal("/b");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a[0].clone(), a[1].clone(), a[2].clone(), b.clone()].into(),
        focused: Some(a[0].id),
        ..WorkspaceState::default()
    });
    app.workspace.resize_viewport(1_000.0);
    let _ = app.restore_worktree_scope();
    app.workspace.native_scroll(250.0, 1_000.0);
    assert!(app.workspace.card(b.id).is_none());

    register_worktrees(&mut app, &["/a", "/b"]);
    let _ = app.select_worktree("/a".into(), false);
    assert!(app.workspace.card(b.id).is_none());
    assert_eq!(app.exposure(b.id), Exposure::Offscreen);
    assert_eq!(app.workspace.camera().offset(), 250.0);
    assert_eq!(app.workspace.focused(), Some(a[0].id));
}

/// A row clicked in the first of five panes' inspector opens second,
/// not in the browser at the end of the strip, and the rows clicked
/// after it reuse that browser rather than opening more.
#[test]
fn a_file_opened_from_a_panes_inspector_opens_directly_after_it() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a"]);
    let shells = [
        terminal("/a"),
        terminal("/a"),
        terminal("/a"),
        terminal("/a"),
    ];
    let far = repository("/a");
    let ids = shells
        .iter()
        .chain([&far])
        .map(|card| card.id)
        .collect::<Vec<_>>();
    app.durable = Arc::new(WorkspaceState {
        cards: shells
            .iter()
            .chain([&far])
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        focused: Some(ids[3]),
        ..WorkspaceState::default()
    });
    app.window_geometry.width = 1_600.0;
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    let _ = app.restore_worktree_scope();
    drop(app.workspace.resize_viewport(2_400.0));
    app.open_pane_inspector_now(ids[0]);
    drop(app.update(Message::FocusCard(ids[0])));
    assert!(app.pane_shows_source_control(ids[0]));
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    let open = |app: &mut Cagents, path: &str| {
        drop(app.update(Message::Sidebar(SidebarAction::OpenFile {
            key: key.clone(),
            path: RepoPath::parse(path).unwrap(),
        })));
    };

    open(&mut app, "src/main.rs");
    let opened = app.workspace.focused().unwrap();
    assert!(!ids.contains(&opened), "the far browser is left alone");
    let order = [ids[0], opened, ids[1], ids[2], ids[3], ids[4]];
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
    assert_eq!(app.durable.cards[1].id, opened);

    // The next row, still clicked in pane 1's inspector, replaces it.
    open(&mut app, "src/lib.rs");
    assert_eq!(app.workspace.focused(), Some(opened));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), order);
    assert_eq!(
        app.pending_panel_open.as_ref().map(|open| open.card),
        Some(opened)
    );
}

#[test]
fn file_selection_opens_beside_its_pane_and_leaves_the_inspector_showing_changes() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let editor = repository("/a");
    let shell = terminal("/a");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![editor.clone(), shell.clone()].into(),
        focused: Some(shell.id),
        ..WorkspaceState::default()
    });
    app.window_geometry.width = 1_600.0;
    app.context_sections
        .set_open(context_sections::Section::Workspace, true);
    let _ = app.restore_worktree_scope();
    drop(app.workspace.resize_viewport(2_400.0));
    app.open_pane_inspector_now(shell.id);
    let key = app.sidebar_state.active_worktree().unwrap().clone();
    let _ = app.route_panel_open(
        &key,
        &RepoPath::parse("src/main.rs").unwrap(),
        app.panel_opener(),
    );
    // The browser before the shell is not the one after it, so the file
    // opens in a new browser beside the shell.
    let opened = app.workspace.focused().unwrap();
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        [editor.id, shell.id, opened]
    );
    // The shell's inspector stays open, still drawing the changes the
    // file was chosen from, beside the editor it opened in.
    assert!(app.pane_inspectors.is_open(shell.id));
    assert!(app.pane_shows_source_control(shell.id));
    assert_eq!(
        app.workspace_view_shown(),
        Some(context_sections::WorkspaceView::SourceControl)
    );
    assert!(!app.workspace_inputs_blocked());

    let _ = app.select_worktree("/b".into(), false);
    app.pending_panel_open = None;
    let _ = app.route_panel_open(
        &key,
        &RepoPath::parse("src/main.rs").unwrap(),
        app.panel_opener(),
    );
    assert!(app.pending_panel_open.is_none());
    assert!(app.workspace.cards().is_empty());
}

#[test]
fn legacy_unscoped_terminals_remain_accessible_without_owning_new_worktrees() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    // A connected publisher keeps the new scope's seed pending until the
    // registry answers, as a running window's does.
    let (tx, _requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = tx;
    // These selection checks run after the shared registry has hydrated.
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.settings.default_worktree_pane = settings::DefaultPane::Terminal;
    let legacy = terminal("/home/user");
    let owned = terminal("/repo");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![legacy.clone(), owned.clone()].into(),
        focused: Some(owned.id),
        ..WorkspaceState::default()
    });
    register_worktrees(&mut app, &["/repo", "/other"]);

    let _ = app.select_worktree("/repo".into(), false);
    assert!(app.workspace.card(legacy.id).is_none());
    let _ = app.select_worktree("/other".into(), true);
    // The default terminal waits until the new scope's shared panes load.
    assert!(app.workspace.cards().is_empty());
    acknowledge_empty_default_scope(&mut app);
    assert!(app.workspace.card(legacy.id).is_none());
    assert!(app.workspace.card(owned.id).is_none());
    let focused = app.card_state(app.workspace.focused().unwrap()).unwrap();
    assert!(matches!(&focused.kind, CardKind::Terminal(session)
        if session.launch.working_directory == Path::new("/other")));
    assert_ne!(focused.id, legacy.id);
    assert_eq!(app.durable.cards.len(), 3);
}

#[cfg(unix)]
#[test]
fn canonical_launch_aliases_use_the_nested_owner_without_changing_the_recipe() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let nested = root.join("worktrees/feature");
    std::fs::create_dir_all(nested.join("src")).unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let shell = terminal(alias.join("worktrees/feature/src").to_str().unwrap());
    let editor = repository(alias.to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(
        &mut app,
        &[root.to_str().unwrap(), nested.to_str().unwrap()],
    );
    app.durable = Arc::new(WorkspaceState {
        cards: vec![shell.clone(), editor.clone()].into(),
        ..WorkspaceState::default()
    });
    let _ = app.select_worktree(alias.join("worktrees/feature"), false);
    assert_eq!(app.active_workspace.as_deref(), Some(nested.as_path()));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);
    assert_eq!(app.card_state(shell.id).unwrap().kind, shell.kind);
    let _ = app.select_worktree(alias, false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![editor.id]);
}

#[cfg(unix)]
async fn passive_owner_result(task: Task<Message>) -> Message {
    use iced::futures::StreamExt;
    let mut stream = iced::runtime::task::into_stream(task).unwrap();
    match stream.next().await {
        Some(iced::runtime::Action::Output(cosmic::Action::App(
            message @ Message::PassiveWorktreeOwners(_),
        ))) => message,
        _ => panic!("the passive worktree owner read did not complete"),
    }
}

#[cfg(unix)]
fn pending_owner_request(app: &Cagents) -> Option<u64> {
    app.channel_ui
        .pending_worktree_owners
        .as_ref()
        .map(|read| read.request)
}

#[cfg(unix)]
#[tokio::test]
async fn a_passive_owner_read_reconciles_aliases_and_cannot_replace_a_new_selection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    let nested = root.join("linked");
    let next_root = root.with_file_name("next");
    let next_checkout = next_root.join("linked");
    std::fs::create_dir_all(nested.join("src")).unwrap();
    std::fs::create_dir_all(next_checkout.join("src")).unwrap();
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let shell = terminal(alias.join("linked/src").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
    register_worktrees(&mut app, &[root.to_str().unwrap()]);
    drop(app.select_worktree(root.clone(), false));
    assert_eq!(app.worktree_owners[&shell.id], root);

    // The passive result arrives after the project gains a linked row.
    register_worktrees(
        &mut app,
        &[
            root.to_str().unwrap(),
            nested.to_str().unwrap(),
            next_checkout.to_str().unwrap(),
        ],
    );
    let project = app.sidebar_model.projects[0].id;
    app.repository_load.generations.insert(project, 1);
    let read = app.read_passive_owners(project, 1, root.clone());
    assert_eq!(app.worktree_owners[&shell.id], root);
    app.channel_ui.strip_adoption_pending = true;
    app.adopt_strip_cards();
    assert!(app.channel_ui.strip_adoption_pending);
    let completion = passive_owner_result(read).await;
    drop(app.update(completion));
    assert_eq!(app.worktree_owners[&shell.id], nested);
    assert_eq!(app.card_state(shell.id).unwrap().kind, shell.kind);
    assert!(app.channel_ui.pending_worktree_owners.is_none());

    let read = app.read_passive_owners(project, 1, root);
    drop(app.select_worktree(nested.clone(), false));
    let completion = passive_owner_result(read).await;
    drop(app.update(completion));
    assert_eq!(app.active_workspace.as_ref(), Some(&nested));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);

    let read = app.read_passive_owners(project, 1, nested.clone());
    let first = pending_owner_request(&app);
    for generation in [2, 3] {
        app.repository_load.generations.insert(project, generation);
        let reload = app.read_passive_owners(project, generation, nested.clone());
        assert!(iced::runtime::task::into_stream(reload).is_none());
        assert_eq!(pending_owner_request(&app), first);
    }
    let Message::PassiveWorktreeOwners(read) = passive_owner_result(read).await else {
        unreachable!();
    };
    let next = app.apply_passive_owners(*read);
    assert_ne!(pending_owner_request(&app), first);
    assert!(app.channel_ui.queued_worktree_owners.is_none());
    let Message::PassiveWorktreeOwners(latest) = passive_owner_result(next).await else {
        unreachable!();
    };
    assert_eq!(latest.selection.as_ref().unwrap().repository_generation, 3);
    drop(app.update(Message::PassiveWorktreeOwners(latest)));

    let selected = ChannelId::new();
    let destination = ChannelId::new();
    let previous = ChannelId::new();
    for (ordinal, (id, title, checkout)) in [
        (selected, "Investigation", None),
        (previous, "Previous checkout", Some(nested.clone())),
        (destination, "Current checkout", Some(next_checkout.clone())),
    ]
    .into_iter()
    .enumerate()
    {
        Arc::make_mut(&mut app.durable)
            .channels
            .push(crate::model::ProjectChannel {
                id,
                project_id: project,
                ordinal: ordinal as u32,
                title: title.into(),
                title_source: Default::default(),
                shared: false,
                checkout,
                cards: Vec::new(),
                focused: None,
            });
    }
    app.workspace_model.identity = uuid::Uuid::new_v4();
    let read = app.read_passive_owners(project, 3, nested.clone());
    app.channel_ui.strip_adoption_pending = true;
    let Message::PassiveWorktreeOwners(stale) = passive_owner_result(read).await else {
        unreachable!();
    };
    drop(app.select_channel(selected));
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&next_root, &alias).unwrap();
    app.repository_load.generations.insert(project, 4);
    let adoption = app.apply_passive_owners(*stale);
    assert!(app.channel_ui.pending_worktree_owners.is_some());
    assert!(app.channel_ui.strip_adoption_pending);
    assert!(
        app.durable
            .channels
            .iter()
            .all(|channel| channel.cards.is_empty())
    );
    drop(app.update(passive_owner_result(adoption).await));
    assert_eq!(app.durable.active_channel, Some(selected));
    assert_eq!(app.worktree_owners[&shell.id], next_checkout);
    let adopted = app
        .durable
        .channels
        .iter()
        .find(|channel| channel.cards.contains(&shell.id));
    assert_eq!(adopted.map(|channel| channel.id), Some(destination));
    assert!(app.channel_ui.pending_worktree_owners.is_none());
    assert!(!app.channel_ui.strip_adoption_pending);

    drop(app.select_worktree(nested.clone(), false));
    let read = app.read_passive_owners(project, 4, nested);
    app.channel_ui.strip_adoption_pending = true;
    let Message::PassiveWorktreeOwners(mut failed) = passive_owner_result(read).await else {
        unreachable!();
    };
    failed.aliases = None;
    let adoption = app.apply_passive_owners(*failed);
    assert!(app.channel_ui.pending_worktree_owners.is_some());
    assert!(app.channel_ui.strip_adoption_pending);
    drop(app.update(passive_owner_result(adoption).await));
    assert!(app.channel_ui.pending_worktree_owners.is_none());
    assert!(!app.channel_ui.strip_adoption_pending);
}

#[cfg(unix)]
#[tokio::test]
async fn a_reload_can_finish_while_an_obsolete_owner_read_is_still_pending() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&root).unwrap();
    let first = terminal(directory.path().join("first").to_str().unwrap());
    let second = terminal(directory.path().join("second").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    Arc::make_mut(&mut app.durable).cards = vec![first, second.clone()].into();
    register_worktrees(&mut app, &[root.to_str().unwrap()]);
    let project = app.sidebar_model.projects[0].id;
    drop(app.select_worktree(root.clone(), false));
    app.repository_load.generations.insert(project, 1);
    let obsolete = app.read_passive_owners(project, 1, root.clone());
    let old_request = pending_owner_request(&app);

    Arc::make_mut(&mut app.durable).cards = vec![second].into();
    app.repository_load.generations.insert(project, 2);
    let replacement = app.read_passive_owners(project, 2, root.clone());
    assert_eq!(app.channel_ui.superseded_worktree_owners, old_request);
    let replacement_request = pending_owner_request(&app);
    assert_ne!(replacement_request, old_request);

    Arc::make_mut(&mut app.durable).cards = Vec::new().into();
    app.repository_load.generations.insert(project, 3);
    let queued = app.read_passive_owners(project, 3, root.clone());
    assert!(iced::runtime::task::into_stream(queued).is_none());
    assert_eq!(pending_owner_request(&app), replacement_request);

    let Message::PassiveWorktreeOwners(replacement) = passive_owner_result(replacement).await
    else {
        unreachable!();
    };
    let latest = app.apply_passive_owners(*replacement);
    let Message::PassiveWorktreeOwners(latest) = passive_owner_result(latest).await else {
        unreachable!();
    };
    assert_eq!(latest.selection.as_ref().unwrap().repository_generation, 3);
    drop(app.apply_passive_owners(*latest));
    assert!(pending_owner_request(&app).is_none());
    assert_eq!(app.active_workspace.as_ref(), Some(&root));
    assert!(app.worktree_owners.is_empty());
    assert_eq!(app.channel_ui.superseded_worktree_owners, old_request);

    let Message::PassiveWorktreeOwners(obsolete) = passive_owner_result(obsolete).await else {
        unreachable!();
    };
    assert!(obsolete.aliases.is_none());
    drop(app.apply_passive_owners(*obsolete));
    assert!(app.channel_ui.superseded_worktree_owners.is_none());
    assert!(app.worktree_owners.is_empty());
}

/// A root is resolved once, when it becomes known. One that did not
/// exist yet is tried again only once Projects lists a row there, as it
/// does for a checkout created later; a deleted one is not tried again.
#[cfg(unix)]
#[test]
fn known_roots_resolve_once_and_again_when_a_row_lists_one() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let real = root.as_path().join("real");
    let alias = root.as_path().join("alias");
    std::fs::create_dir_all(real.join("existing")).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let mut known = KnownWorktreeRoots::from_iter([
        alias.join("existing"),
        alias.join("later"),
        alias.join("deleted"),
    ]);
    let mut index = WorktreePathIndex::default();
    let mut projects = SharedRevisioned::new(Vec::new());
    let _ = index.refresh(&known, &projects);
    known.resolve_new(&index);
    let roots = known.canonical.roots.clone();
    assert_eq!(roots[&real.join("existing")], [alias.join("existing")]);
    assert_eq!(roots[&alias.join("later")], [alias.join("later")]);
    assert_eq!(roots[&alias.join("deleted")], [alias.join("deleted")]);
    assert_eq!(known.canonical.resolutions, 3);

    // Nothing new: every form is reused, even once the directory exists.
    std::fs::create_dir_all(real.join("later")).unwrap();
    let _ = index.refresh(&known, &projects);
    known.resolve_new(&index);
    assert_eq!(known.canonical.resolutions, 3);

    // The checkout gains its row, so it is resolved; the deleted root,
    // still without one, is not tried again.
    projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        alias.join("existing"),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            alias.join("later"),
            None,
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    ));
    let _ = index.refresh(&known, &projects);
    known.resolve_new(&index);
    let roots = known.canonical.roots.clone();
    assert_eq!(known.canonical.resolutions, 4);
    assert_eq!(roots[&real.join("later")], [alias.join("later")]);
    assert!(!roots.contains_key(&alias.join("later")));
    assert_eq!(roots[&alias.join("deleted")], [alias.join("deleted")]);

    // A newly known root is resolved alone.
    std::fs::create_dir_all(real.join("new")).unwrap();
    assert!(known.insert(alias.join("new")));
    assert!(!known.insert(alias.join("new")));
    let _ = index.refresh(&known, &projects);
    known.resolve_new(&index);
    let roots = known.canonical.roots.clone();
    assert_eq!(known.canonical.resolutions, 5);
    assert_eq!(roots[&real.join("new")], [alias.join("new")]);

    // A row can list a checkout still being created. It is tried on each
    // pass until it exists.
    known.insert(alias.join("creating"));
    projects[0].worktrees.push(SidebarWorktree::new(
        crate::model::WorktreeId::new(),
        alias.join("creating"),
        None,
        false,
        false,
        None,
        None,
        None,
    ));
    let _ = index.refresh(&known, &projects);
    known.resolve_new(&index);
    assert_eq!(known.canonical.resolutions, 7, "known, then listed");
    known.resolve_new(&index);
    assert_eq!(known.canonical.resolutions, 8);
    std::fs::create_dir_all(real.join("creating")).unwrap();
    known.resolve_new(&index);
    assert_eq!(known.canonical.resolutions, 9);
    assert_eq!(
        known.canonical.roots[&real.join("creating")],
        [alias.join("creating")]
    );
    known.resolve_new(&index);
    assert_eq!(known.canonical.resolutions, 9);
}

/// A checkout deleted after it was resolved still owns the panes filed
/// under the path it became known by, as it did while it existed.
#[cfg(unix)]
#[test]
fn a_deleted_checkout_known_through_an_alias_keeps_its_panes() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("real");
    let alias = directory.path().join("alias");
    let root = alias.join("repo");
    let nested = root.join("worktrees/feature");
    std::fs::create_dir_all(real.join("repo/worktrees/feature/src")).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let shell = terminal(nested.join("src").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(
        &mut app,
        &[root.to_str().unwrap(), nested.to_str().unwrap()],
    );
    app.durable = Arc::new(WorkspaceState {
        cards: vec![shell.clone()].into(),
        ..WorkspaceState::default()
    });
    let _ = app.select_worktree(nested.clone(), false);
    assert_eq!(app.worktree_owners[&shell.id], nested);
    std::fs::remove_dir_all(real.join("repo/worktrees")).unwrap();
    app.refresh_worktree_owners(None);
    assert_eq!(app.worktree_owners[&shell.id], nested);
}

/// Switching worktrees resolves only the panes' directories and the
/// selection, never the roots already known.
#[cfg(unix)]
#[test]
fn switching_worktrees_reuses_the_known_roots_canonical_forms() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    let nested = root.join("worktrees/feature");
    std::fs::create_dir_all(nested.join("src")).unwrap();
    let shell = terminal(nested.join("src").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(
        &mut app,
        &[root.to_str().unwrap(), nested.to_str().unwrap()],
    );
    app.durable = Arc::new(WorkspaceState {
        cards: vec![shell.clone()].into(),
        ..WorkspaceState::default()
    });
    let _ = app.select_worktree(nested.clone(), false);
    let resolved = app.known_worktree_roots.canonical.resolutions;
    assert!(resolved >= 2, "both rows were resolved once");
    let _ = app.select_worktree(root.clone(), false);
    let _ = app.select_worktree(nested.clone(), false);
    assert_eq!(app.known_worktree_roots.canonical.resolutions, resolved);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![shell.id]);
}

#[test]
fn missing_worktree_is_not_a_navigation_row_but_its_session_remains_reachable() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("deleted-worktree");
    assert!(worktree_directory_available(directory.path()));
    assert!(!worktree_directory_available(&missing));
    let shell = terminal(missing.to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.durable = Arc::new(WorkspaceState {
        cards: vec![shell.clone()].into(),
        ..WorkspaceState::default()
    });
    let _ = app.select_worktree(directory.path().into(), false);
    assert!(app.workspace.cards().is_empty());
    assert!(app.card_state(shell.id).unwrap().existence.is_open());
}

fn restored(path: &Path, existence: Existence) -> WorktreeState {
    WorktreeState {
        id: crate::model::WorktreeId::new(),
        project_id: ProjectId::new(),
        generation: 3,
        path: path.into(),
        branch: None,
        existence,
    }
}

#[test]
fn restored_records_of_missing_worktrees_are_retired_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut worktrees = [
        restored(directory.path(), Existence::Open),
        restored(&directory.path().join("removed"), Existence::Open),
        restored(&directory.path().join("deleted"), removed_outside()),
    ];
    let retired = retire_missing_worktrees(&[], &mut worktrees);
    assert_eq!(
        retired
            .iter()
            .map(|worktree| worktree.id)
            .collect::<Vec<_>>(),
        [worktrees[1].id]
    );
    assert!(worktrees[0].existence.is_open());
    assert!(!worktrees[1].existence.is_open());
    assert!(retire_missing_worktrees(&[], &mut worktrees).is_empty());
}

/// A main checkout kept apart from its Git directory is still known when the
/// app starts without it. A missing linked worktree is never taken for one.
#[test]
fn a_missing_separate_checkout_keeps_its_restored_record() {
    let directory = tempfile::tempdir().unwrap();
    let [metadata, checkout, linked] =
        ["metadata", "repo", "linked"].map(|name| directory.path().join(name));
    std::fs::create_dir(&metadata).unwrap();
    let project = ProjectState {
        id: ProjectId::new(),
        generation: 0,
        name: "repo".into(),
        repository: metadata.clone(),
        kind: ProjectKind::Git,
        existence: Existence::Open,
    };
    let start = |paths: &[&Path]| {
        let mut rows: Vec<_> = paths
            .iter()
            .map(|path| WorktreeState {
                project_id: project.id,
                ..restored(path, Existence::Open)
            })
            .collect();
        let projects = std::slice::from_ref(&project);
        let retired = retire_missing_worktrees(projects, &mut rows).len();
        (retired, restored_primary(&project, &rows))
    };
    assert_eq!(start(&[&checkout]), (0, Some(checkout.clone())));
    // Beside the Git directory's own row, neither is needed any more.
    assert_eq!(start(&[&metadata, &linked]), (1, None));
    assert_eq!(start(&[&checkout, &metadata]), (1, None));
    // Without it, one of these is the main checkout's, so both stay: closing
    // one could leave a linked worktree's as the only row.
    assert_eq!(start(&[&checkout, &linked]), (0, None));
    std::fs::create_dir(&linked).unwrap();
    assert_eq!(start(&[&checkout, &linked]), (0, None));
}

#[test]
fn deleted_nested_worktree_keeps_its_sessions_out_of_the_parent_scope() {
    for restored_without_row in [false, true] {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let parent = terminal("/repo");
        let retained = terminal("/repo/worktrees/deleted/src");
        app.durable = Arc::new(WorkspaceState {
            cards: vec![parent.clone(), retained.clone()].into(),
            ..WorkspaceState::default()
        });
        if restored_without_row {
            // Startup seeds boundaries from durable worktree records before
            // removing missing rows from navigation.
            app.known_worktree_roots
                .insert("/repo/worktrees/deleted".into());
        } else {
            register_worktrees(&mut app, &["/repo", "/repo/worktrees/deleted"]);
            let _ = app.select_worktree("/repo".into(), false);
        }
        register_worktrees(&mut app, &["/repo"]);
        let _ = app.select_worktree("/repo".into(), false);
        assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![parent.id]);
        assert_eq!(app.exposure(retained.id), Exposure::Offscreen);
        assert!(app.card_state(retained.id).unwrap().existence.is_open());
    }
}

#[test]
fn cloned_and_reopened_nested_editors_keep_their_workspace_on_restart() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let nested = root.join("src");
    std::fs::create_dir(&nested).unwrap();
    let source = repository(nested.to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.durable = Arc::new(WorkspaceState {
        cards: vec![source.clone()].into(),
        focused: Some(source.id),
        active_worktree: Some(root.clone()),
        card_scopes: HashMap::from([(source.id, root.clone())]).into(),
        ..WorkspaceState::default()
    });
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        root.clone(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            root.clone(),
            None,
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    let _ = app.restore_worktree_scope();

    let _ = app.clone_focused_pane();
    let cloned = app.workspace.focused().unwrap();
    assert_ne!(cloned, source.id);
    assert_eq!(app.worktree_owners[&cloned], root);
    let _ = app.select_worktree(root.clone(), false);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![source.id, cloned]
    );

    let _ = app.begin_card_close(cloned);
    assert_eq!(app.workspace.pending_close().unwrap().unmounting, cloned);
    // The native focus handoff publishes CommitClose after the reserved
    // pane yields focus. Drive that acknowledgement before reopening.
    let _ = app.update(Message::CommitClose(cloned));
    assert!(!app.card_state(cloned).unwrap().existence.is_open());
    assert!(!app.durable.card_scopes.contains_key(&cloned));
    let _ = app.run_workspace_command(
        crate::workspace_widget::GlobalShortcut::ReopenPane,
        cosmic::iced::keyboard::Modifiers::empty(),
    );
    let reopened = app.workspace.focused().unwrap();
    assert_ne!(reopened, cloned);
    assert_ne!(reopened, source.id);
    assert_eq!(app.worktree_owners[&reopened], root);
    assert_eq!(app.durable.card_scopes[&reopened], root);

    // Reconstruct from the serialized durable state, with empty ownership
    // caches, using the same startup projection as a fresh application.
    let saved = serde_json::to_string(app.durable.as_ref()).unwrap();
    let mut restarted = super::super::tests::context_inspector_test_app(false);
    restarted.durable = Arc::new(serde_json::from_str(&saved).unwrap());
    restarted.sidebar_model = app.sidebar_model.clone();
    restarted.worktree_owners.clear();
    restarted.workspace = Cagents::rebuild_workspace(&restarted.durable);
    restarted.workspace.resize_viewport(1_280.0);
    let _ = restarted.restore_worktree_scope();
    assert_eq!(
        restarted.workspace.order().collect::<Vec<_>>(),
        vec![source.id, reopened]
    );
    assert_eq!(restarted.workspace.focused(), Some(reopened));
    assert_eq!(restarted.worktree_owners[&source.id], root);
    assert_eq!(restarted.worktree_owners[&reopened], root);
    assert!(!restarted.workspace.order().any(|id| id == cloned));
}

#[test]
fn ownership_uses_the_longest_component_root() {
    let roots = [Path::new("/repo"), Path::new("/repo/nested")];
    assert_eq!(
        worktree_root(Path::new("/repo/nested/src"), roots.into_iter()),
        Some(Path::new("/repo/nested"))
    );
    assert_eq!(
        worktree_root(Path::new("/repo/src"), roots.into_iter()),
        Some(Path::new("/repo"))
    );
    assert_eq!(
        worktree_root(Path::new("/repo-fix/src"), roots.into_iter()),
        None
    );
}

#[test]
fn worktree_path_index_is_kept_until_its_roots_or_rows_change() {
    fn row(id: WorktreeId, path: &str) -> SidebarWorktree {
        SidebarWorktree::new(id, path.into(), None, false, false, None, None, None)
    }
    let (folder, repository) = (ProjectId::new(), ProjectId::new());
    let (folder_row, shared_row, nested_row) =
        (WorktreeId::new(), WorktreeId::new(), WorktreeId::new());
    let mut projects = SharedRevisioned::new(vec![
        SidebarProject::new(
            folder,
            RepositoryId::new(),
            "Folder".into(),
            "/root".into(),
            vec![row(folder_row, "/root")],
            vec![],
        )
        .with_kind(ProjectKind::Folder),
        SidebarProject::new(
            repository,
            RepositoryId::new(),
            "Repository".into(),
            "/root".into(),
            vec![row(shared_row, "/root"), row(nested_row, "/root/nested")],
            vec![],
        ),
    ]);
    let folder_key = projects[0].folder_key().unwrap();
    let mut known = KnownWorktreeRoots::from_iter([PathBuf::from("/known")]);
    let mut index = WorktreePathIndex::default();
    let _ = index.refresh(&known, &projects);
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        1,
        "unchanged rows and roots keep the index"
    );
    // Both projects list /root, so it is a row of each; attention goes to
    // the first loaded row there, the folder's own.
    assert_eq!(
        index.rows(Path::new("/root")),
        [(folder, folder_row), (repository, shared_row)]
    );
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((folder_key.project_id, folder_key.worktree_id))
    );
    assert_eq!(
        (&index).resolve(Path::new("/root/nested/src")),
        Some(Path::new("/root/nested"))
    );
    assert_eq!(
        (&index).resolve(Path::new("/known/src")),
        Some(Path::new("/known"))
    );
    assert_eq!((&index).resolve(Path::new("/elsewhere")), None);

    projects[1].worktrees[1].created_at_unix_ms = Some(1);
    let _ = index.refresh(&known, &projects);
    projects[1].channels.clear();
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        1,
        "nothing else of a row or its project rebuilds the index"
    );

    projects[1].worktrees[1] = row(nested_row, "/root/moved");
    let _ = index.refresh(&known, &projects);
    assert_eq!(index.generation(), 2, "a moved row rebuilds the index");
    assert_eq!(index.rows(Path::new("/root/nested")), []);
    assert_eq!(
        (&index).resolve(Path::new("/root/moved/src")),
        Some(Path::new("/root/moved"))
    );

    known.insert("/admitted".into());
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        3,
        "a newly known root rebuilds the index"
    );
    assert_eq!(
        (&index).resolve(Path::new("/admitted/src")),
        Some(Path::new("/admitted"))
    );

    let folder_project = projects.remove(0);
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        4,
        "a removed project rebuilds the index"
    );
    assert_eq!(index.rows(Path::new("/root")), [(repository, shared_row)]);
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((repository, shared_row))
    );

    projects.push(folder_project);
    let _ = index.refresh(&known, &projects);
    assert_eq!(index.generation(), 5, "an added project rebuilds the index");
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((repository, shared_row)),
        "the first project listing a path owns its attention"
    );
    projects.swap(0, 1);
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        6,
        "reordered projects rebuild the index"
    );
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((folder_key.project_id, folder_key.worktree_id))
    );

    projects[0].kind = ProjectKind::Git;
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        7,
        "a folder becoming a repository rebuilds"
    );
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((folder, folder_row)),
        "without its folder key, the project's own row is first"
    );
    projects[1].kind = ProjectKind::Folder;
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.generation(),
        8,
        "a repository becoming a folder rebuilds"
    );
    let became_folder = projects[1].folder_key().unwrap();
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((folder, folder_row))
    );
    projects.swap(0, 1);
    let _ = index.refresh(&known, &projects);
    assert_eq!(
        index.first_row(Path::new("/root")),
        Some((became_folder.project_id, became_folder.worktree_id)),
        "a folder's key comes before its rows"
    );
    assert_eq!(
        index.rows(Path::new("/root")),
        [(repository, shared_row), (folder, folder_row)]
    );
}

#[test]
fn indexed_roots_match_component_matching_for_nested_and_relative_paths() {
    let roots = [
        Path::new("/repo"),
        Path::new("/repo/nested"),
        Path::new("/repo/nested/../other"),
        Path::new("relative"),
        Path::new("relative/child"),
        Path::new(""),
    ];
    let indexed = WorktreeRoots::new(roots.into_iter());
    for directory in [
        "/repo/nested/src",
        "/repo/src",
        "/repo-fix/src",
        "/repo/nested/../other/file",
        "relative/child/file",
        "relative-other/file",
        "",
    ] {
        let directory = Path::new(directory);
        assert_eq!(
            indexed.resolve(directory),
            worktree_root(directory, roots.into_iter()),
            "{directory:?}"
        );
    }
}

/// A lookup that hashes only its own ancestors finds what matching against
/// every known and listed root finds.
#[test]
fn a_single_lookup_finds_the_nearest_known_or_listed_root() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    app.known_worktree_roots = KnownWorktreeRoots::from_iter(
        ["/repo", "/repo/nested", "/gone/deep/checkout"].map(PathBuf::from),
    );
    let row = |path: &str| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None);
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo/.git".into(),
        vec![row("/repo/nested/listed"), row("/gone/deep")],
        vec![],
    )];
    // Before the rows are indexed, then after.
    for _ in 0..2 {
        for (directory, root) in [
            ("/repo/src", Some("/repo")),
            ("/repo/nested/src", Some("/repo/nested")),
            ("/repo/nested/listed/src", Some("/repo/nested/listed")),
            ("/gone/deep/src", Some("/gone/deep")),
            ("/gone/deep/checkout/src", Some("/gone/deep/checkout")),
            ("/repo-fix/src", None),
        ] {
            let directory = Path::new(directory);
            let root = root.map(Path::new);
            assert_eq!(app.nearest_worktree_root(directory), root, "{directory:?}");
            assert_eq!(
                app.lazy_worktree_roots().resolve(directory),
                root,
                "{directory:?}"
            );
        }
        app.refresh_worktree_paths();
        app.view_topology_revision();
    }

    // The set kept for the shared views is only gone by while it is current.
    assert!(app.kept_worktree_roots().is_some());
    *app.sidebar_model.projects[0].worktrees = vec![row("/repo-fix")];
    let roots = app.lazy_worktree_roots();
    assert_eq!(
        roots.resolve(Path::new("/repo-fix/src")),
        Some(Path::new("/repo-fix"))
    );
    assert_eq!(roots.resolve(Path::new("/gone/deep/src")), None);
}

/// Looking a directory's ancestors up names the worktree and project that
/// comparing it with every one of them does, whether the rows are indexed,
/// changed since, or only moved.
#[test]
fn a_directory_is_placed_as_comparing_every_worktree_places_it() {
    let row = |path: &str| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None);
    let project = |repository: &str, rows: Vec<SidebarWorktree>| {
        SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            repository.into(),
            repository.into(),
            rows,
            Vec::new(),
        )
    };
    let mut relocated = project("/moved/git-dir", vec![row("/main"), row("/main/feature")]);
    relocated.primary = Some("/main".into());
    let mut app = super::super::tests::context_inspector_test_app(false);
    *app.sidebar_model.projects = vec![
        project(
            "/repo/.git",
            vec![row("/repo"), row("/repo/.worktrees/a"), row("/shared")],
        ),
        relocated,
        project(
            "/other/.git",
            vec![row("/repo/.worktrees/a/nested"), row("/shared")],
        ),
        project("/notes", Vec::new()).with_kind(ProjectKind::Folder),
        // A folder inside a checkout, and one another project has a row at.
        project("/repo/docs", Vec::new()).with_kind(ProjectKind::Folder),
        project("/main/feature", Vec::new()).with_kind(ProjectKind::Folder),
    ];
    let indexed = |app: &Cagents| {
        app.worktree_paths
            .describes(&app.known_worktree_roots, &app.sidebar_model.projects)
    };
    // Each directory's worktree, then its project, then the worktree or
    // folder an editor opens on.
    let expected = [
        ("/repo/src", "/repo", "/repo/.git", "/repo"),
        (
            "/repo/.worktrees/a/src",
            "/repo/.worktrees/a",
            "/repo/.git",
            "/repo/.worktrees/a",
        ),
        (
            "/repo/.worktrees/a/nested",
            "/repo/.worktrees/a/nested",
            "/other/.git",
            "/repo/.worktrees/a/nested",
        ),
        ("/repo/.git/hooks", "/repo", "/repo/.git", "/repo"),
        ("/repo/docs/today.md", "/repo", "/repo/docs", "/repo/docs"),
        // Two projects list it, and the last has it.
        ("/shared/src", "/shared", "/other/.git", "/shared"),
        // The key of a project whose main checkout is elsewhere is no
        // worktree, but panes started there are still that project's.
        ("/moved/git-dir/src", "", "/moved/git-dir", ""),
        ("/main/src", "/main", "/moved/git-dir", "/main"),
        (
            "/main/feature/src",
            "/main/feature",
            "/main/feature",
            "/main/feature",
        ),
        ("/other/src", "", "/other/.git", ""),
        ("/notes/today.md", "", "/notes", "/notes"),
        // A prefix of a name is not a parent.
        ("/repository", "", "", ""),
        ("relative/src", "", "", ""),
    ];
    let check = |app: &Cagents| {
        for (directory, worktree, project, checkout) in expected {
            let directory = Path::new(directory);
            let some = |path: &'static str| (!path.is_empty()).then(|| Path::new(path));
            let listed = app.listed_worktree_holding(directory);
            assert_eq!(
                listed.map(|(_, worktree)| worktree.path.as_path()),
                some(worktree),
                "{directory:?}"
            );
            assert_eq!(
                app.project_holding(directory)
                    .map(|project| project.repository.as_path()),
                some(project),
                "{directory:?}"
            );
            assert_eq!(
                app.listed_checkout_holding(directory)
                    .map(|key| key.canonical_path)
                    .as_deref(),
                some(checkout),
                "{directory:?}"
            );
        }
        // Listed at the very path: the first project that has it as its folder
        // or as a worktree, and the first with a worktree there. The key of a
        // project whose main checkout is elsewhere stands for that checkout.
        for (path, listed, worktree) in [
            ("/repo", "/repo/.git", "/repo/.git"),
            ("/repo/src", "", ""),
            ("/repo/.git", "", ""),
            ("/repo/docs", "/repo/docs", ""),
            ("/shared", "/repo/.git", "/repo/.git"),
            ("/moved/git-dir", "/moved/git-dir", ""),
            ("/main/feature", "/moved/git-dir", "/moved/git-dir"),
            ("/notes", "/notes", ""),
        ] {
            let some = |path: &'static str| (!path.is_empty()).then(|| Path::new(path));
            let repository = |key: &ActiveWorktreeKey| {
                app.sidebar_model
                    .project(key.project_id)
                    .map(|project| project.repository.as_path())
            };
            let key = app.worktree_at(Path::new(path));
            assert_eq!(key.as_ref().and_then(repository), some(listed), "{path}");
            let place = if path == "/moved/git-dir" {
                "/main"
            } else {
                path
            };
            assert!(key.is_none_or(|key| key.canonical_path == Path::new(place)));
            assert_eq!(
                app.first_worktree_at(Path::new(path))
                    .map(|(project, _)| project.repository.as_path()),
                some(worktree),
                "{path}"
            );
        }
        // A workspace can open a listed folder or row. A shared pane
        // also recognizes the project's Git directory and its parent.
        for (path, checkout, scope) in [
            ("/shared", Some(("/repo/.git", true)), "/repo/.git"),
            (
                "/main/feature",
                Some(("/moved/git-dir", true)),
                "/moved/git-dir",
            ),
            ("/repo/docs", Some(("/repo/docs", false)), "/repo/docs"),
            ("/moved/git-dir", None, "/moved/git-dir"),
            ("/other", None, "/other/.git"),
            ("/repo/src", None, ""),
        ] {
            let path = Path::new(path);
            assert_eq!(
                app.checkout_project(path)
                    .map(|(project, row)| (project.repository.as_path(), row.is_some())),
                checkout.map(|(repository, row)| (Path::new(repository), row)),
                "{path:?}"
            );
            assert_eq!(
                app.worktree_view_scope(path),
                (!scope.is_empty()).then(|| crate::workspace_model::views::Scope::Worktree {
                    repository: scope.into(),
                    path: path.to_owned(),
                }),
                "{path:?}"
            );
        }
        // One project's own worktrees, though another's is nearer.
        let first = app
            .sidebar_model
            .projects
            .iter()
            .find(|project| project.repository == Path::new("/repo/.git"))
            .unwrap()
            .id;
        for (directory, worktree) in [
            ("/shared/src", Some("/shared")),
            ("/repo/.worktrees/a/nested", Some("/repo/.worktrees/a")),
            ("/main/src", None),
        ] {
            let (owner, held) = (
                app.worktree_holding(Some(first), Path::new(directory)),
                app.project_worktree_holding(first, Path::new(directory)),
            );
            assert!(owner.is_none_or(|(project, _)| project.id == first));
            assert_eq!(
                held.map(|worktree| worktree.path.as_path()),
                worktree.map(Path::new),
                "{directory}"
            );
        }
    };
    assert!(!indexed(&app));
    check(&app);
    app.refresh_worktree_paths();
    assert!(indexed(&app));
    check(&app);
    let opened = app
        .listed_checkout_holding(Path::new("/main/feature/src"))
        .unwrap();
    assert_eq!(
        opened.project_id, app.sidebar_model.projects[5].id,
        "of a row and a folder at one path, the later project's"
    );
    // No row moved among its own project's, so the index still holds.
    app.sidebar_model
        .projects
        .insert(0, project("/empty/.git", Vec::new()));
    assert!(indexed(&app));
    check(&app);

    // A row that went is gone at once.
    app.sidebar_model.projects[1].worktrees.remove(1);
    assert!(!indexed(&app));
    let parent = |app: &Cagents| {
        app.listed_worktree_holding(Path::new("/repo/.worktrees/a/src"))
            .map(|(_, worktree)| worktree.path.clone())
    };
    assert_eq!(parent(&app).as_deref(), Some(Path::new("/repo")));
    app.refresh_worktree_paths();
    assert!(indexed(&app));
    assert_eq!(parent(&app).as_deref(), Some(Path::new("/repo")));
}

#[test]
fn scope_switches_preserve_durable_cards_and_global_browser_descriptors() {
    let mut a = terminal("/repo/src");
    // Shell title updates do not move ownership into another worktree.
    a.title = "/repo/nested".into();
    let a_editor = repository("/repo");
    let b = terminal("/repo/nested/src");
    let b_editor = repository("/repo/nested");
    let mut browser = repository("/unused");
    browser.kind = CardKind::Browser(crate::model::BrowserSession {
        id: BrowserId::new(),
        current_url: Url::parse("https://example.com/current").unwrap(),
        history: vec![Url::parse("https://example.com/previous").unwrap()],
        history_index: 0,
        scroll_x: 12.0,
        scroll_y: 42.0,
        fidelity: BrowserRestoreFidelity::UrlOnly,
    });
    let state = WorkspaceState {
        cards: vec![
            a.clone(),
            a_editor.clone(),
            browser.clone(),
            b.clone(),
            b_editor.clone(),
        ]
        .into(),
        focused: Some(a.id),
        ..WorkspaceState::default()
    };
    let before = state.clone();
    let roots = [Path::new("/repo"), Path::new("/repo/nested")];
    let owners = HashMap::new();
    let a_view = scope_descriptor(&state, roots[0], &roots, &owners, Some(a.id));
    let b_view = scope_descriptor(&state, roots[1], &roots, &owners, Some(b.id));
    let returned = scope_descriptor(&state, roots[0], &roots, &owners, a_view.focused);
    assert_eq!(a_view.cards, vec![a, a_editor, browser.clone()].into());
    assert_eq!(b_view.cards, vec![browser, b, b_editor].into());
    assert_eq!(returned, a_view);
    assert_eq!(state, before);
}

#[test]
fn insertion_anchors_to_durable_focus_across_hidden_cards() {
    let a = terminal("/a");
    let hidden = terminal("/b");
    let next = terminal("/a");
    let state = WorkspaceState {
        cards: vec![a.clone(), hidden.clone(), next.clone()].into(),
        focused: Some(a.id),
        ..WorkspaceState::default()
    };
    let roots = [Path::new("/a"), Path::new("/b")];
    let scoped = scope_descriptor(&state, roots[0], &roots, &HashMap::new(), Some(a.id));
    let workspace = Cagents::rebuild_workspace(&scoped);
    let indices = insertion_indices(workspace.cards(), &state.cards, Some(a.id));
    assert_eq!(indices, (1, 1));
    let added = terminal("/a");
    let mut inserted = state.clone();
    inserted.cards.insert(indices.1, added.clone());
    let restored = scope_descriptor(&inserted, roots[0], &roots, &HashMap::new(), Some(added.id));
    assert_eq!(restored.cards, vec![a, added, next].into());
    assert_eq!(inserted.cards[2], hidden);
    assert_eq!(
        insertion_indices(workspace.cards(), &state.cards, None),
        (2, 3)
    );
}

#[test]
fn a_device_window_opens_new_terminals_where_its_panes_are() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_TERMINAL_DIRECTORY";
    const TEST: &str =
        "app::worktree_ui::tests::a_device_window_opens_new_terminals_where_its_panes_are";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
        name: "directory-test".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("directory-test")).unwrap();
    assert!(crate::device::is_remote());

    // Paths on the device, which this computer need not have.
    let mut app = super::super::tests::context_inspector_test_app(false);
    let other = terminal("/device/other");
    let failed = terminal("/device/repo/src");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![other.clone(), failed.clone()].into(),
        focused: Some(other.id),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    app.active_workspace = None;
    assert_eq!(
        app.terminal_directory(),
        Some(PathBuf::from("/device/other"))
    );
    assert_eq!(
        app.failed_pane_directory(failed.id),
        Some(PathBuf::from("/device/repo/src"))
    );
    // The shell's reported directory leads, as on this computer.
    app.terminal_ui
        .working_directories
        .insert(other.id, PathBuf::from("/device/other/build"));
    assert_eq!(
        app.terminal_directory(),
        Some(PathBuf::from("/device/other/build"))
    );
}

/// A terminal or conversation opened in another directory, such as
/// where the focused shell has moved, opens beside the pane it was
/// opened from, and stays in that view (#6967).
#[test]
fn panes_opened_in_another_directory_join_the_view_the_window_shows() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let (first, shell) = open_a_terminal_elsewhere(&mut app, "/repo", "/elsewhere/x");
    drop(app.new_native_chat(crate::agent::Provider::Codex, Some(PathBuf::from("/other"))));
    let chat = app.workspace.focused().unwrap();
    assert_ne!(chat, shell);
    assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
    let view = vec![first, shell, chat];
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), view);
    assert_eq!(
        app.durable.card_scopes.get(&chat),
        Some(&PathBuf::from("/repo"))
    );
    // Still there once the view is left and shown again.
    let _ = app.select_worktree("/elsewhere/x".into(), false);
    assert!(!app.workspace.order().any(|card| card == shell));
    let _ = app.select_worktree("/repo".into(), false);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), view);

    // A pane opened in the view's own directory needs no filing.
    let CardKind::Terminal(home) = &terminal("/repo").kind else {
        unreachable!()
    };
    drop(app.add_terminal_recipe(home.launch.clone()));
    let at_home = app.workspace.focused().unwrap();
    assert!(app.workspace.order().any(|card| card == at_home));
    assert!(!app.durable.card_scopes.contains_key(&at_home));
    assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
}

/// A device window, whose new terminals follow the focused one's
/// directory on the device (#6963), keeps its view the same way.
#[test]
fn a_device_window_keeps_its_view_when_a_terminal_opens_elsewhere() {
    const CHILD: &str = "CAGENTS_TEST_DEVICE_TERMINAL_VIEW";
    const TEST: &str =
        "app::worktree_ui::tests::a_device_window_keeps_its_view_when_a_terminal_opens_elsewhere";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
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
        name: "view-test".into(),
        host: "fixture-device".into(),
        executable: "cagents".into(),
    })
    .unwrap();
    crate::device::select(Some("view-test")).unwrap();
    assert!(crate::device::is_remote());
    let mut app = super::super::tests::context_inspector_test_app(false);
    open_a_terminal_elsewhere(&mut app, "/device/repo", "/device/elsewhere");
}

/// A shell opened in another project's directory joins the view it was opened
/// from, and closes with that view's project, so its tab says where it works.
#[test]
fn a_terminal_opened_in_another_project_is_marked_with_where_it_works() {
    let works_in = |elsewhere: &str| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        *app.sidebar_model.projects = [
            ("repo", vec![("/repo", "main"), ("/repo-fix", "fix")]),
            ("api", vec![("/api", "trunk")]),
        ]
        .into_iter()
        .map(|(name, checkouts)| {
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                name.into(),
                checkouts[0].0.into(),
                checkouts
                    .into_iter()
                    .map(|(path, branch)| {
                        SidebarWorktree::new(
                            crate::model::WorktreeId::new(),
                            path.into(),
                            Some(branch.into()),
                            false,
                            false,
                            None,
                            None,
                            None,
                        )
                    })
                    .collect(),
                Vec::new(),
            )
        })
        .collect();
        let (first, shell) = open_a_terminal_elsewhere(&mut app, "/repo", elsewhere);
        app.refresh_worktree_paths();
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&first].works_in, None);
        app.card_chrome[&shell].works_in.clone()
    };
    assert_eq!(
        works_in("/api/src").as_deref(),
        Some("Works in api · trunk")
    );
    assert_eq!(
        works_in("/elsewhere").as_deref(),
        Some("Works in /elsewhere")
    );
    assert_eq!(works_in("/repo-fix"), None, "the same project's checkout");
}

/// A pane shown in another project whose working project has been closed says
/// `"Works in <name>, which is closed"` (for both main checkouts matched via
/// `closed_projects` and linked worktrees matched via open agent records), and
/// returns to its normal branch label once the project reopens.
#[test]
fn a_pane_working_in_a_closed_project_says_so_and_clears_on_reopen() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            Some("main".into()),
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    let (_first, shell) = open_a_terminal_elsewhere(&mut app, "/repo", "/api/src");
    app.refresh_worktree_paths();

    // Unrelated closed project: /api/src still falls back to the path.
    app.workspace_model
        .closed_projects
        .push(PathBuf::from("/other/.git"));
    drop(app.sync_chrome());
    assert_eq!(
        app.card_chrome[&shell].works_in.as_deref(),
        Some("Works in /api/src")
    );

    // Once /api/.git is in closed_projects, the pane says so by project name.
    app.workspace_model
        .closed_projects
        .push(PathBuf::from("/api/.git"));
    drop(app.sync_chrome());
    assert_eq!(
        app.card_chrome[&shell].works_in.as_deref(),
        Some("Works in api, which is closed")
    );

    // Reopening `api` restores the normal project + branch label on `shell`.
    app.workspace_model
        .closed_projects
        .retain(|path| path != Path::new("/api/.git"));
    app.sidebar_model.projects.push(SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "api".into(),
        "/api/.git".into(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            "/api".into(),
            Some("trunk".into()),
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    ));
    app.refresh_worktree_paths();
    drop(app.sync_chrome());
    assert_eq!(
        app.card_chrome[&shell].works_in.as_deref(),
        Some("Works in api · trunk")
    );

    // An open agent working in a linked worktree outside primary_checkout
    // also resolves through its agent record once its project closes again.
    app.sidebar_model
        .projects
        .retain(|project| project.name != "api");
    app.workspace_model
        .closed_projects
        .push(PathBuf::from("/api/.git"));
    let (_first2, linked_shell) = open_a_terminal_elsewhere(&mut app, "/repo", "/wt/api-feature");
    let linked_session = match &app.card_state(linked_shell).unwrap().kind {
        CardKind::Terminal(session) => session.clone(),
        _ => unreachable!(),
    };
    app.workspace_model
        .agents
        .push(crate::agent_execution::Agent {
            name: Some("worker".into()),
            id: crate::model::AgentId::from_uuid(linked_shell.as_uuid()),
            origin: crate::agent_execution::Origin::User,
            spec: crate::agent_execution::Spec {
                provider: crate::agent::Provider::Claude,
                account: None,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
                surface: crate::agent_execution::Surface::Terminal,
                target: crate::agent_execution::Target {
                    repository: PathBuf::from("/api/.git"),
                    directory: PathBuf::from("/wt/api-feature"),
                    placement: None,
                },
            },
            placement: crate::agent_execution::Placement::Worktree {
                repository: PathBuf::from("/repo/.git"),
                path: PathBuf::from("/repo"),
            },
            session: Some(crate::agent_execution::HostedSession::Terminal(
                linked_session,
            )),
            console: None,
            created_ms: 0,
            closed: false,
        });
    app.refresh_worktree_paths();
    drop(app.sync_chrome());
    assert_eq!(
        app.card_chrome[&linked_shell].works_in.as_deref(),
        Some("Works in api, which is closed")
    );
}

/// A folder that isn't a Git project lists no checkouts, and a shell in its
/// channel that works in a directory no project holds is marked all the same.
/// One inside the folder is at home, also when it got there by a link.
#[cfg(unix)]
#[test]
fn a_terminal_opened_outside_a_folder_project_is_marked_with_where_it_works() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let folder = root.join("notes");
    let drafts = folder.join("drafts");
    let outside = root.join("elsewhere");
    let link = root.join("link");
    std::fs::create_dir_all(&drafts).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    let works_in = |directory: &Path| {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let project = ProjectId::new();
        *app.sidebar_model.projects = vec![
            SidebarProject::new(
                project,
                RepositoryId::new(),
                "notes".into(),
                folder.clone(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        ];
        drop(app.update(Message::Sidebar(SidebarAction::OpenRepository {
            project_id: project,
            repository: folder.clone(),
        })));
        assert!(app.durable.active_channel.is_some(), "the folder's channel");
        let CardKind::Terminal(session) = &terminal(directory.to_str().unwrap()).kind else {
            unreachable!()
        };
        drop(app.add_terminal_recipe(session.launch.clone()));
        let shell = app.workspace.focused().unwrap();
        app.refresh_worktree_paths();
        drop(app.sync_chrome());
        app.card_chrome[&shell].works_in.clone()
    };
    assert_eq!(
        works_in(&outside),
        Some(format!(
            "Works in {}",
            crate::ui_controls::display_path(&outside)
        ))
    );
    assert_eq!(works_in(&drafts), None, "inside the folder");
    assert_eq!(works_in(&link.join("drafts")), None, "inside, by a link");
}

/// Workspace home keeps a new terminal no worktree claims beside the
/// panes it holds, and opens the view of one a worktree claims, which
/// home cannot hold.
#[test]
fn workspace_home_keeps_new_terminals_no_worktree_claims() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let adopted = terminal("/scratch");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![adopted.clone()].into(),
        focused: Some(adopted.id),
        ..WorkspaceState::default()
    });
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            "/repo".into(),
            None,
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    assert_eq!(app.active_workspace, None);
    let open = |app: &mut Cagents, directory: &str| {
        let CardKind::Terminal(session) = &terminal(directory).kind else {
            unreachable!()
        };
        drop(app.add_terminal_recipe(session.launch.clone()));
        app.workspace.focused().unwrap()
    };

    let loose = open(&mut app, "/elsewhere");
    assert_eq!(app.active_workspace, None);
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![adopted.id, loose]
    );

    let claimed = open(&mut app, "/repo/src");
    assert_eq!(app.active_workspace, Some(PathBuf::from("/repo")));
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![claimed]);
}

/// Opens a terminal at `elsewhere` from one at `view`, which the window
/// shows, and checks it opens beside it in that view. The two cards.
fn open_a_terminal_elsewhere(app: &mut Cagents, view: &str, elsewhere: &str) -> (CardId, CardId) {
    let first = terminal(view);
    app.durable = Arc::new(WorkspaceState {
        cards: vec![first.clone()].into(),
        focused: Some(first.id),
        ..WorkspaceState::default()
    });
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    let _ = app.select_worktree(view.into(), false);
    assert_eq!(app.active_workspace, Some(PathBuf::from(view)));
    let CardKind::Terminal(session) = &terminal(elsewhere).kind else {
        unreachable!()
    };
    drop(app.add_terminal_recipe(session.launch.clone()));
    let shell = app.workspace.focused().unwrap();
    assert_ne!(shell, first.id);
    assert_eq!(app.active_workspace, Some(PathBuf::from(view)));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![first.id, shell]
    );
    assert_eq!(
        app.durable.card_scopes.get(&shell),
        Some(&PathBuf::from(view))
    );
    (first.id, shell)
}

#[test]
fn selecting_worktrees_restores_focus_without_creating_or_removing_terminals() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    let a_first = terminal("/repo/src");
    let a_focused = terminal("/repo");
    let b = terminal("/repo/nested/src");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a_first.clone(), b.clone(), a_focused.clone()].into(),
        focused: Some(a_focused.id),
        ..WorkspaceState::default()
    });
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        ["/repo", "/repo/nested", "/empty"]
            .into_iter()
            .map(|path| {
                SidebarWorktree::new(
                    crate::model::WorktreeId::new(),
                    path.into(),
                    None,
                    false,
                    false,
                    None,
                    None,
                    None,
                )
            })
            .collect(),
        Vec::new(),
    )];
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    let _ = app.restore_worktree_scope();
    assert_eq!(app.workspace.focused(), Some(a_focused.id));
    assert_eq!(app.terminal_directory(), Some(PathBuf::from("/repo")));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![a_first.id, a_focused.id]
    );

    let _ = app.select_worktree("/repo/nested".into(), true);
    assert_eq!(app.workspace.order().collect::<Vec<_>>(), vec![b.id]);
    assert_eq!(app.workspace.focused(), Some(b.id));
    assert_eq!(
        app.terminal_directory(),
        Some(PathBuf::from("/repo/nested"))
    );
    assert_eq!(app.exposure(a_focused.id), Exposure::Offscreen);
    assert_eq!(
        app.sidebar_state.active_worktree().unwrap().canonical_path,
        PathBuf::from("/repo/nested")
    );

    // A restart reconstructs ownership from the saved launch directory,
    // including a legacy terminal launched below the registered root.
    let mut restarted = super::super::tests::context_inspector_test_app(false);
    restarted.durable = Arc::clone(&app.durable);
    restarted.sidebar_model = app.sidebar_model.clone();
    restarted.workspace = Cagents::rebuild_workspace(&restarted.durable);
    restarted.workspace.resize_viewport(1_280.0);
    let _ = restarted.restore_worktree_scope();
    assert_eq!(restarted.workspace.order().collect::<Vec<_>>(), vec![b.id]);
    assert_eq!(restarted.workspace.focused(), Some(b.id));
    assert_eq!(
        restarted.terminal_directory(),
        Some(PathBuf::from("/repo/nested"))
    );

    let _ = app.select_worktree("/repo".into(), true);
    assert_eq!(app.workspace.focused(), Some(a_focused.id));
    assert_eq!(
        app.workspace.order().collect::<Vec<_>>(),
        vec![a_first.id, a_focused.id]
    );
    assert_eq!(app.workspace.viewport_width(), 1_280.0);
    assert_eq!(app.exposure(b.id), Exposure::Offscreen);
    assert_eq!(
        app.durable
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        vec![a_first.id, b.id, a_focused.id]
    );
    assert!(
        app.durable
            .cards
            .iter()
            .all(|card| card.existence.is_open())
    );

    let _ = app.select_worktree("/empty".into(), false);
    assert!(app.workspace.cards().is_empty());
    assert_eq!(app.terminal_directory(), Some(PathBuf::from("/empty")));
    assert_eq!(
        app.sidebar_state.active_worktree().unwrap().canonical_path,
        PathBuf::from("/empty")
    );
    assert_eq!(app.durable.cards.len(), 3);
}

/// Opening worktrees from the sidebar changes where this window is and
/// nothing else: the durable state follows each click at once, and the
/// burst is handed to the writer once.
#[test]
fn opening_worktrees_from_the_sidebar_saves_once_after_the_burst() {
    use super::super::terminal_output_tests::persists;
    let mut app = super::super::tests::context_inspector_test_app(false);
    let a = terminal("/repo");
    let b = terminal("/repo/nested");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a.clone(), b.clone()].into(),
        focused: Some(a.id),
        ..WorkspaceState::default()
    });
    *app.sidebar_model.projects = vec![SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        "repo".into(),
        "/repo".into(),
        ["/repo", "/repo/nested"]
            .into_iter()
            .map(|path| {
                SidebarWorktree::new(
                    crate::model::WorktreeId::new(),
                    path.into(),
                    None,
                    false,
                    false,
                    None,
                    None,
                    None,
                )
            })
            .collect(),
        Vec::new(),
    )];
    app.workspace = Cagents::rebuild_workspace(&app.durable);
    app.workspace.resize_viewport(1_280.0);
    let _ = app.restore_worktree_scope();

    let saved = persists();
    for (path, card) in [("/repo/nested", &b), ("/repo", &a), ("/repo/nested", &b)] {
        let project = &app.sidebar_model.projects[0];
        let worktree = project
            .worktrees
            .iter()
            .find(|worktree| worktree.path == std::path::Path::new(path))
            .unwrap();
        let open = SidebarAction::OpenWorktree {
            project_id: project.id,
            worktree_id: worktree.id,
            path: path.into(),
        };
        drop(app.update(Message::Sidebar(open)));
        assert_eq!(app.workspace.focused(), Some(card.id));
        assert_eq!(
            app.durable.active_worktree.as_deref(),
            Some(std::path::Path::new(path))
        );
        assert_eq!(persists(), saved, "a click alone waits for the burst");
    }
    drop(app.update(Message::NavigationSaveDue(app.navigation_save_generation)));
    assert_eq!(persists(), saved + 1, "the burst is saved once");
}

#[test]
fn application_close_protects_unsaved_editors_in_hidden_worktrees() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let editor = repository("/a");
    app.durable = Arc::new(WorkspaceState {
        cards: vec![editor.clone(), terminal("/b")].into(),
        focused: Some(editor.id),
        ..WorkspaceState::default()
    });
    app.cards.insert(
        editor.id,
        CardRuntime::Repository(Box::new(RepositoryRuntime::dirty_fixture(editor.id))),
    );
    let _ = app.select_worktree("/b".into(), false);
    assert!(app.workspace.card(editor.id).is_none());
    let main = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    let _ = app.update(Message::WindowCloseRequested(main));
    assert_eq!(
        app.dialogs
            .dirty_repository_close
            .as_ref()
            .map(|close| close.card),
        Some(editor.id)
    );
}

#[test]
fn browser_focus_does_not_replace_persisted_worktree_selection() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let a = terminal("/a");
    let b = terminal("/b");
    let mut browser = terminal("/unused");
    browser.kind = CardKind::Browser(crate::model::BrowserSession {
        id: BrowserId::new(),
        current_url: Url::parse("https://example.invalid").unwrap(),
        history: vec![Url::parse("https://example.invalid").unwrap()],
        history_index: 0,
        scroll_x: 0.0,
        scroll_y: 0.0,
        fidelity: BrowserRestoreFidelity::UrlOnly,
    });
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a.clone(), b.clone(), browser.clone()].into(),
        focused: Some(a.id),
        ..WorkspaceState::default()
    });
    let _ = app.restore_worktree_scope();
    let _ = app.select_worktree("/b".into(), false);
    let update = app.workspace.focus(browser.id).unwrap();
    let _ = app.apply_viewport(update, false, DurableChange::None);
    let mut restarted = super::super::tests::context_inspector_test_app(false);
    restarted.durable = Arc::clone(&app.durable);
    restarted.sidebar_model = app.sidebar_model.clone();
    let _ = restarted.restore_worktree_scope();
    assert_eq!(restarted.terminal_directory(), Some(PathBuf::from("/b")));
    assert_eq!(restarted.workspace.focused(), Some(browser.id));
    assert!(restarted.workspace.card(a.id).is_none());
    let _ = restarted.select_worktree("/a".into(), false);
    assert_eq!(restarted.workspace.focused(), Some(a.id));
}

#[test]
fn a_created_nested_worktree_opens_in_its_own_channel_with_a_terminal_there() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("worktrees/topic");
    let project = ProjectId::new();
    let mut app = super::super::tests::context_inspector_test_app(false);
    // A connected publisher keeps the new scope's seed pending until the
    // registry answers, as a running window's does.
    let (tx, _requests) = super::super::workspace_model_sync::test_model_channel();
    app.workspace_model_tx = tx;
    // These selection checks run after the shared registry has hydrated.
    app.workspace_model.identity = uuid::Uuid::new_v4();
    app.settings.default_channel_pane = settings::DefaultPane::Terminal;
    let parent_terminal = terminal(root.path().to_str().unwrap());
    app.durable = Arc::new(WorkspaceState {
        cards: vec![parent_terminal.clone()].into(),
        focused: Some(parent_terminal.id),
        ..WorkspaceState::default()
    });
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        root.path().into(),
        vec![SidebarWorktree::new(
            crate::model::WorktreeId::new(),
            root.path().into(),
            Some("main".into()),
            false,
            false,
            None,
            None,
            None,
        )],
        Vec::new(),
    )];
    let _ = app.restore_worktree_scope();
    let _ = app.update(Message::WorktreeCreated {
        project_id: project,
        repository: root.path().into(),
        worktree: WorktreeRecord {
            id: crate::model::WorktreeId::new(),
            path: nested.clone(),
            head_oid: None,
            branch: Some("refs/heads/topic".into()),
            detached: false,
            bare: false,
            lock: crate::repository::WorktreeLock::default(),
            prunable_reason: None,
            created_at_unix_ms: None,
        },
        warnings: Vec::new(),
    });
    // The parent's strip keeps its own pane, which is not the new
    // worktree's: the new worktree gets a channel of its own, which this
    // window made and so knows to be empty without waiting for the
    // registry.
    let [channel] = &app.durable.channels[..] else {
        panic!("the new worktree's channel");
    };
    assert_eq!(app.durable.active_channel, Some(channel.id));
    assert_eq!(channel.checkout.as_deref(), Some(nested.as_path()));
    assert_eq!(channel.title, "topic");
    assert_eq!(app.terminal_directory(), Some(nested.clone()));
    assert_eq!(app.durable.cards.len(), 2);
    assert!(app.workspace.card(parent_terminal.id).is_none());
    let terminal = app.card_state(app.workspace.focused().unwrap()).unwrap();
    assert!(
        matches!(&terminal.kind, CardKind::Terminal(session) if session.launch.working_directory == nested)
    );
}

/// The sidebar draws worktrees newest first, and a worktree the user has
/// just made is the newest one there is. Its only creation evidence used
/// to be the destination's filesystem birth time, which overlay and
/// network mounts do not keep, so the created row reached the sidebar
/// timeless, sorted after every row that had a time, and among the
/// timeless rows fell back to path - which put a new `zulu-new` below an
/// older `alpha-old` until a later reload happened to patch it from the
/// journal. The creation instant now travels with the created record.
#[test]
fn a_created_worktree_renders_below_the_primary_and_above_an_older_sibling() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    // Git records the destination it was given, and the journal settles
    // against canonical paths, so the fixture has to agree with both.
    let repository = repository.canonicalize().unwrap();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "base",
    ]);
    git(&["worktree", "add", "-b", "alpha-old", "worktrees/alpha-old"]);

    let service = RepositoryService::system("git");
    let store = crate::persistence::StateStore::open(
        root.path().join("state.sqlite"),
        crate::model::BootId::new("worktree-order-test"),
    )
    .unwrap();
    let destination = repository.join("worktrees/zulu-new");
    let request = CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        setup_intent: None,
        repository: repository.clone(),
        managed_root: repository.join("worktrees"),
        managed_ignore_root: None,
        destination: destination.clone(),
        branch: crate::repository::ValidatedBranchName::parse("zulu-new").unwrap(),
        base: crate::repository::BaseRevision::LocalBranch(
            crate::repository::ValidatedBranchName::parse("main").unwrap(),
        ),
        track: false,
        replaces_missing: false,
        operation_id: crate::model::OperationId::new(),
    };
    let (progress, _progress) = async_channel::bounded(8);
    let report = service.create_worktree_journaled(
        &store,
        &request,
        1,
        &CancellationToken::new(),
        &progress,
    );
    assert_eq!(
        report.state,
        crate::repository::WorktreeOperationState::Created,
        "{report:?}"
    );

    // Stand in for a filesystem that keeps no birth time: strip the listed
    // time out of the durable journal and recover the operation from it,
    // so the creation instant can only reach the sidebar by being carried
    // through the outcome.
    let journaled = store.journaled_worktree_operations().unwrap().remove(0);
    let mut timeless = journaled.payload.clone();
    timeless["outcome"]["worktree"]["created_at_unix_ms"] = serde_json::Value::Null;
    store
        .update_operation(
            journaled.id,
            &journaled.payload,
            &timeless,
            journaled.status,
        )
        .unwrap();
    let report = service
        .rehydrate_worktree_operations(&store)
        .unwrap()
        .remove(0);

    let older = repository.join("worktrees/alpha-old");
    let project = ProjectId::new();
    let mut app = super::super::tests::context_inspector_test_app(false);
    *app.sidebar_model.projects = vec![SidebarProject::new(
        project,
        RepositoryId::new(),
        "repo".into(),
        repository.clone(),
        service
            .list_worktrees(&repository, &CancellationToken::new())
            .unwrap()
            .into_iter()
            .filter(|record| record.path != destination)
            .map(|mut record| {
                // Same filesystem, so the rows Git listed are timeless too.
                record.created_at_unix_ms = None;
                SidebarWorktree::from_repository(&record, None)
            })
            .collect(),
        Vec::new(),
    )];
    let _ = app.restore_worktree_scope();
    let Some(WorktreeCreationOutcome::Created { worktree, warnings }) = report.outcome else {
        panic!("a created operation reports its outcome");
    };
    let _ = app.update(Message::WorktreeCreated {
        project_id: project,
        repository: repository.clone(),
        worktree,
        warnings,
    });

    let entry = &app.sidebar_model.projects[0];
    assert_eq!(
        sidebar::worktrees_in_display_order(
            entry,
            crate::settings::WorktreeSort::Newest,
            entry.worktrees.iter(),
        )
        .iter()
        .map(|row| row.path.as_path())
        .collect::<Vec<_>>(),
        vec![repository.as_path(), destination.as_path(), older.as_path()]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn repository_loaded_for_unchanged_roots_performs_no_canonicalize_calls() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    let mut worktree_paths = Vec::with_capacity(12);
    for index in 0..12 {
        let path = if index == 0 {
            root.clone()
        } else {
            root.join(format!("worktrees/wt-{index:02}"))
        };
        std::fs::create_dir_all(&path).unwrap();
        worktree_paths.push(path);
    }
    let project_id = ProjectId::new();
    let repo_id = RepositoryId::new();
    let worktree_ids: Vec<_> = (0..worktree_paths.len())
        .map(|_| crate::model::WorktreeId::new())
        .collect();
    let make_loaded = || {
        let worktrees = worktree_paths
            .iter()
            .zip(&worktree_ids)
            .enumerate()
            .map(|(index, (path, id))| {
                (
                    WorktreeRecord {
                        id: *id,
                        path: path.clone(),
                        head_oid: None,
                        branch: Some(format!("refs/heads/wt-{index:02}")),
                        detached: false,
                        bare: false,
                        lock: crate::repository::WorktreeLock::default(),
                        prunable_reason: None,
                        created_at_unix_ms: Some(1_000 + index as i64),
                    },
                    None,
                )
            })
            .collect::<Vec<_>>();
        let canonical_paths = worktree_paths
            .iter()
            .map(|path| (path.clone(), Some(path.clone())))
            .collect();
        super::super::LoadedRepository {
            project: crate::model::ProjectState {
                kind: ProjectKind::Git,
                id: project_id,
                generation: 0,
                name: "repo".into(),
                repository: root.join(".git"),
                existence: Existence::Open,
            },
            name_from_checkout: true,
            repository: Some(crate::repository::RepositoryInfo {
                id: repo_id,
                selected_path: root.clone(),
                common_dir: root.join(".git"),
                git_dir: root.join(".git"),
                worktree_root: Some(root.clone()),
                is_bare: false,
            }),
            primary: None,
            missing_checkout: None,
            worktrees,
            canonical_paths,
            github: GitHubAvailability::NotAssociated,
            review_binding: None,
            head_repositories: HashMap::new(),
        }
    };

    let mut app = super::super::tests::context_inspector_test_app(false);
    let subdir = worktree_paths[3].join("src");
    std::fs::create_dir_all(&subdir).unwrap();
    let shell = terminal(worktree_paths[3].to_str().unwrap());
    let nested_shell = terminal(subdir.to_str().unwrap());
    Arc::make_mut(&mut app.durable).cards = vec![shell.clone(), nested_shell.clone()].into();
    app.repository_load.generations.insert(project_id, 1);

    // Initial RepositoryLoaded seeds all 12 worker-canonicalized worktrees
    // without calling canonicalize on the UI thread.
    UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
    drop(app.update(Message::RepositoryLoaded {
        open_cards: false,
        project_id,
        generation: 1,
        result: Ok(Box::new(make_loaded())),
    }));
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);

    // First selection resolves the uncached subdirectory card once (not the
    // 12 already-seeded worktrees), then caches it.
    drop(app.select_worktree(worktree_paths[0].clone(), false));
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 1);
    assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
    assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);

    // Switching across all 12 worktrees reuses cached canonical forms for
    // every root and card directory with zero UI-thread canonicalize calls.
    UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
    for path in &worktree_paths {
        drop(app.select_worktree(path.clone(), false));
    }
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
    assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
    assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);

    // Repeated RepositoryLoaded for the unchanged root set performs zero
    // UI-thread canonicalize calls and spawns no passive owner worker.
    for generation in 2..=4 {
        app.repository_load
            .generations
            .insert(project_id, generation);
        drop(app.update(Message::RepositoryLoaded {
            open_cards: false,
            project_id,
            generation,
            result: Ok(Box::new(make_loaded())),
        }));
        assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
        assert!(app.channel_ui.pending_worktree_owners.is_none());
    }
    assert_eq!(app.worktree_owners[&shell.id], worktree_paths[3]);
    assert_eq!(app.worktree_owners[&nested_shell.id], worktree_paths[3]);
}

#[cfg(unix)]
#[tokio::test]
async fn passive_folder_load_resolves_symlink_aliases_off_the_ui_thread() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let real_folder = root.join("real-folder");
    let alias_folder = root.join("alias-folder");
    std::fs::create_dir_all(real_folder.join("sub")).unwrap();
    std::os::unix::fs::symlink(&real_folder, &alias_folder).unwrap();

    let shell = terminal(real_folder.join("sub").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
    let folder_id = ProjectId::new();
    *app.sidebar_model.projects = vec![
        SidebarProject::new(
            folder_id,
            RepositoryId::new(),
            "alias-folder".into(),
            alias_folder.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    ];

    UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
    let background = app.refresh_sidebar_worktree_panes();
    assert_eq!(
        UI_CANONICALIZE_CALLS.with(|calls| calls.get()),
        0,
        "folder root discovery must not canonicalize synchronously on the UI thread"
    );
    assert!(app.channel_ui.pending_worktree_owners.is_some());

    let completion = passive_owner_result(background).await;
    drop(app.update(completion));
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
    assert_eq!(app.worktree_owners[&shell.id], alias_folder);
    assert!(app.channel_ui.pending_worktree_owners.is_none());
}

#[test]
fn loaded_paths_become_roots_only_when_admitted_and_keep_their_worker_forms() {
    let mut known = KnownWorktreeRoots::default();
    let existing = PathBuf::from("/tmp/loaded-existing");
    let alias = PathBuf::from("/tmp/loaded-alias");
    let real = PathBuf::from("/tmp/loaded-real");
    known.insert(existing.clone());
    let generation = known.generation();

    known.seed_loaded_paths(&HashMap::from([
        (existing.clone(), Some(existing.clone())),
        (alias.clone(), Some(real.clone())),
    ]));
    assert!(
        !known.contains(&alias),
        "a load must not make its paths roots ahead of strip adoption"
    );
    assert_eq!(known.generation(), generation);
    assert_eq!(
        known.cached_canonical(&existing, false),
        Some(Some(existing.clone())),
        "a known root takes its fresh form at once"
    );

    known.canonical.pending.clear();
    assert!(known.insert(alias.clone()));
    assert!(known.contains(&alias));
    assert_ne!(known.generation(), generation);
    assert!(
        known.canonical.pending.is_empty(),
        "an admitted path uses the worker's form instead of resolving here"
    );
    assert_eq!(
        known.cached_canonical(&alias, false),
        Some(Some(real.clone()))
    );
    assert_eq!(known.aliases(&real), std::slice::from_ref(&alias));
}

#[test]
fn seed_canonical_paths_evicts_directory_aliases_on_retarget_and_handles_vanished_roots() {
    let mut known = KnownWorktreeRoots::default();
    let alias = PathBuf::from("/tmp/alias-root");
    let real_a = PathBuf::from("/tmp/real-a");
    let real_b = PathBuf::from("/tmp/real-b");
    let sub = alias.join("src");
    let other = PathBuf::from("/tmp/other/src");

    known.seed_canonical_paths(&HashMap::from([(alias.clone(), Some(real_a.clone()))]));
    known.record_directory_alias(sub.clone(), Some(real_a.join("src")));
    known.record_directory_alias(other.clone(), Some(other.clone()));
    known.canonical.synced_owners = Some((1, 1));

    // Retargeting the existing root to real_b updates canonical_of/roots and
    // evicts cached subdirectory aliases under the retargeted root only.
    known.seed_canonical_paths(&HashMap::from([(alias.clone(), Some(real_b.clone()))]));
    assert_eq!(
        known.cached_canonical(&alias, false),
        Some(Some(real_b.clone()))
    );
    assert!(known.aliases(&real_a).is_empty());
    assert_eq!(known.aliases(&real_b), std::slice::from_ref(&alias));
    assert_eq!(known.cached_canonical(&sub, false), None);
    assert_eq!(
        known.cached_canonical(&other, false),
        Some(Some(other.clone()))
    );
    assert_eq!(known.canonical.synced_owners, None);

    // Recording a subdirectory alias again and seeding None (vanished root)
    // clears canonical_of, moves the root to unresolved, and evicts aliases.
    known.record_directory_alias(sub.clone(), Some(real_b.join("src")));
    known.canonical.synced_owners = Some((2, 2));
    known.seed_canonical_paths(&HashMap::from([(alias.clone(), None)]));
    assert_eq!(known.cached_canonical(&alias, false), Some(None));
    assert!(known.aliases(&real_b).is_empty());
    assert_eq!(known.aliases(&alias), std::slice::from_ref(&alias));
    assert!(known.canonical.unresolved.contains(&alias));
    assert_eq!(known.cached_canonical(&sub, false), None);
    assert_eq!(known.cached_canonical(&other, false), Some(Some(other)));
    assert_eq!(known.canonical.synced_owners, None);
}

#[cfg(unix)]
#[tokio::test]
async fn passive_folder_load_during_inflight_owner_read_drains_after_stale_completion() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let real_folder = root.join("real-folder");
    let alias_folder = root.join("alias-folder");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(real_folder.join("sub")).unwrap();
    std::os::unix::fs::symlink(&real_folder, &alias_folder).unwrap();

    let shell = terminal(real_folder.join("sub").to_str().unwrap());
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &[repo.to_str().unwrap()]);
    Arc::make_mut(&mut app.durable).cards = vec![shell.clone()].into();
    let project = app.sidebar_model.projects[0].id;
    drop(app.select_worktree(repo.clone(), false));
    app.repository_load.generations.insert(project, 1);

    // Start an in-flight passive owner read for `repo`.
    let inflight = app.read_passive_owners(project, 1, repo.clone());
    assert!(app.channel_ui.pending_worktree_owners.is_some());

    // While it is in flight, a Folder symlink project arrives and queues
    // background alias resolution without touching disk on the UI thread.
    app.sidebar_model.projects.push(
        SidebarProject::new(
            ProjectId::new(),
            RepositoryId::new(),
            "alias-folder".into(),
            alias_folder.clone(),
            Vec::new(),
            Vec::new(),
        )
        .with_kind(ProjectKind::Folder),
    );
    UI_CANONICALIZE_CALLS.with(|calls| calls.set(0));
    let queued = app.refresh_sidebar_worktree_panes();
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
    assert!(iced::runtime::task::into_stream(queued).is_none());
    assert!(app.channel_ui.queued_background_worktree_owners);

    // Make the in-flight selection stale with no strip adoption pending.
    app.workspace_view_generation += 1;
    app.channel_ui.strip_adoption_pending = false;
    let Message::PassiveWorktreeOwners(stale) = passive_owner_result(inflight).await else {
        unreachable!();
    };
    let drained = app.apply_passive_owners(*stale);
    assert!(!app.channel_ui.queued_background_worktree_owners);
    assert!(
        app.channel_ui.pending_worktree_owners.is_some(),
        "stale completion must drain the queued background Folder owner read"
    );

    let completion = passive_owner_result(drained).await;
    drop(app.update(completion));
    assert_eq!(UI_CANONICALIZE_CALLS.with(|calls| calls.get()), 0);
    assert_eq!(app.worktree_owners[&shell.id], alias_folder);
    assert!(app.channel_ui.pending_worktree_owners.is_none());
}

fn offscreen_channel_focus_fixture() -> (Cagents, ChannelId, ChannelId, CardId) {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/repo"]);
    let project_id = app.sidebar_model.projects[0].id;
    let panes: [CardState; 6] = std::array::from_fn(|_| terminal("/repo"));
    let other = terminal("/repo");
    let focused = panes[0].id;
    let (a, b) = (ChannelId::new(), ChannelId::new());
    let mut cards = panes.to_vec();
    cards.push(other.clone());
    app.durable = Arc::new(WorkspaceState {
        cards: cards.into(),
        active_channel: Some(a),
        channels: vec![
            ProjectChannel {
                title_source: Default::default(),
                id: a,
                project_id,
                title: "Alpha".into(),
                ordinal: 0,
                shared: false,
                focused: Some(focused),
                cards: panes.iter().map(|card| card.id).collect(),
                checkout: None,
            },
            ProjectChannel {
                title_source: Default::default(),
                id: b,
                project_id,
                title: "Beta".into(),
                ordinal: 1,
                shared: false,
                focused: Some(other.id),
                cards: vec![other.id],
                checkout: None,
            },
        ],
        ..WorkspaceState::default()
    });
    app.workspace.resize_viewport(1_000.0);
    drop(app.restore_worktree_scope());
    drop(app.project_workspace(false));
    assert_eq!(app.durable.active_channel, Some(a));
    assert_eq!(app.workspace.focused(), Some(focused));
    (app, a, b, focused)
}

/// Switching back to a channel whose focused pane was scrolled offscreen
/// (unmounted) must bring it into view and move keyboard focus off the sidebar
/// row; when the focused pane is still mounted in overscan, the exact saved
/// scroll position is preserved and focus still moves to the pane.
#[test]
fn returning_to_a_channel_with_an_offscreen_focused_pane_reveals_and_focuses_it() {
    // Each `terminal` card has `width_fraction: 0.7`, so at `viewport_width = 1_000.0`
    // `focused` (`panes[0]`) spans `[0.0, 700.0)` and `overscan = 360.0`:
    // - `scroll = 2_000.0`: overscan `[1_640.0, 3_360.0)` -> `Offscreen` (unmounted)
    // - `scroll = 800.0`: viewport `[800.0, 1_800.0)`, overscan `[440.0, 2_160.0)` -> `Overscan`
    for (scroll, expected_visibility, reveals) in [
        (2_000.0, VisibilityClass::Offscreen, true),
        (800.0, VisibilityClass::Overscan, false),
    ] {
        let (mut app, a, b, focused) = offscreen_channel_focus_fixture();
        let _ = app.workspace.native_scroll(scroll, 1_000.0);
        assert_eq!(
            app.workspace.visibility(focused),
            Some(expected_visibility),
            "scroll {scroll}"
        );
        assert!(!app.workspace.is_in_viewport(focused), "scroll {scroll}");

        drop(app.handle_channel_ui(channel_ui::Action::Open(b)));
        assert_eq!(app.durable.active_channel, Some(b));
        assert_eq!(app.channel_places[&a].offset, scroll);

        let row_a = sidebar::selection_row_focus_id(sidebar::SelectionRow::Channel(a));
        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.focus(&row_a);
        assert_eq!(window.focused(), Some(row_a));

        let task = window
            .app
            .update(Message::Sidebar(SidebarAction::OpenChannel {
                channel_id: a,
            }));
        window.run_operations(task);

        assert_eq!(window.app.durable.active_channel, Some(a));
        assert_eq!(window.app.workspace.focused(), Some(focused));
        if reveals {
            assert_eq!(window.app.workspace.camera().offset(), 0.0);
            assert!(
                window.app.workspace.is_in_viewport(focused),
                "scroll {scroll}: unmounted focused pane must be revealed in viewport"
            );
            assert_eq!(
                window.app.workspace.visibility(focused),
                Some(VisibilityClass::Visible),
                "scroll {scroll}"
            );
        } else {
            assert_eq!(
                window.app.workspace.camera().offset(),
                scroll,
                "mounted overscan pane keeps its exact saved offset"
            );
            assert_eq!(
                window.app.workspace.visibility(focused),
                Some(VisibilityClass::Overscan),
                "scroll {scroll}"
            );
        }
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(focused)),
            "scroll {scroll}: keyboard focus must move off the sidebar button"
        );
    }
}

/// Clicking the already-active channel in the sidebar while its focused pane
/// is scrolled out of view must reveal the pane and return keyboard focus to
/// it instead of stranding focus on the sidebar button.
#[test]
fn reopening_the_active_channel_with_an_offscreen_focused_pane_reveals_and_focuses_it() {
    for (scroll, expected_visibility) in [
        (2_000.0, VisibilityClass::Offscreen),
        (800.0, VisibilityClass::Overscan),
    ] {
        let (mut app, a, _b, focused) = offscreen_channel_focus_fixture();
        let _ = app.workspace.native_scroll(scroll, 1_000.0);
        assert_eq!(
            app.workspace.visibility(focused),
            Some(expected_visibility),
            "scroll {scroll}"
        );
        assert!(!app.workspace.is_in_viewport(focused), "scroll {scroll}");

        let row_a = sidebar::selection_row_focus_id(sidebar::SelectionRow::Channel(a));
        let mut window = super::super::tests::Keyboard::new(&mut app);
        window.focus(&row_a);
        assert_eq!(window.focused(), Some(row_a));

        let task = window
            .app
            .update(Message::Sidebar(SidebarAction::OpenChannel {
                channel_id: a,
            }));
        window.run_operations(task);

        assert_eq!(window.app.workspace.focused(), Some(focused));
        assert_eq!(
            window.app.workspace.visibility(focused),
            Some(VisibilityClass::Visible),
            "scroll {scroll}"
        );
        assert!(
            window.app.workspace.rests_in_view(focused),
            "scroll {scroll}: focused pane must scroll back into view"
        );
        assert_eq!(
            window.focused(),
            Some(window.app.card_keyboard_focus(focused)),
            "scroll {scroll}: keyboard focus must move off the sidebar button"
        );
    }
}

/// Intermediate `navigate_to_channel` on the already-active channel (such as
/// before focusing another card in that channel) must not prematurely reveal
/// or claim an old offscreen focused pane.
#[test]
fn intermediate_navigate_to_channel_on_active_channel_does_not_reveal_old_offscreen_pane() {
    let (mut app, a, _b, focused) = offscreen_channel_focus_fixture();
    let _ = app.workspace.native_scroll(2_000.0, 1_000.0);
    assert_eq!(
        app.workspace.visibility(focused),
        Some(VisibilityClass::Offscreen)
    );

    drop(app.navigate_to_channel(a));

    assert_eq!(app.workspace.focused(), Some(focused));
    assert_eq!(app.workspace.camera().offset(), 2_000.0);
    assert_eq!(app.workspace.camera().target(), 2_000.0);
    assert_eq!(
        app.workspace.visibility(focused),
        Some(VisibilityClass::Offscreen)
    );
}

/// Background (`unasked`) channel switches keep the saved scroll offset even
/// when the focused pane is offscreen, leaving keyboard focus wherever the
/// user placed it.
#[test]
fn unasked_channel_switch_preserves_offscreen_offset_and_sidebar_focus() {
    let (mut app, a, b, focused) = offscreen_channel_focus_fixture();
    let _ = app.workspace.native_scroll(2_000.0, 1_000.0);
    assert_eq!(
        app.workspace.visibility(focused),
        Some(VisibilityClass::Offscreen)
    );
    drop(app.handle_channel_ui(channel_ui::Action::Open(b)));
    assert_eq!(app.channel_places[&a].offset, 2_000.0);

    let row_a = sidebar::selection_row_focus_id(sidebar::SelectionRow::Channel(a));
    let mut window = super::super::tests::Keyboard::new(&mut app);
    window.focus(&row_a);

    let shown = window.app.unasked(|app| app.select_channel(a));
    window.run_operations(shown);

    assert_eq!(window.app.durable.active_channel, Some(a));
    assert_eq!(window.app.workspace.focused(), Some(focused));
    assert_eq!(window.app.workspace.camera().offset(), 2_000.0);
    assert_eq!(
        window.app.workspace.visibility(focused),
        Some(VisibilityClass::Offscreen)
    );
    assert_eq!(window.focused(), Some(row_a));
}

/// A channel left while its strip slides is at rest when it is next shown,
/// where the strip was heading, and the channel shown meanwhile stays where it
/// is.
#[test]
fn a_channel_left_while_its_strip_slides_returns_where_it_was_heading() {
    // Back before the slide would have ended, and after.
    for away in [Duration::from_millis(16), Duration::from_secs(1)] {
        let (mut app, a, b, _) = offscreen_channel_focus_fixture();
        let chosen = app.workspace.order().nth(2).unwrap();
        drop(app.update(Message::FocusCard(chosen)));
        let started = app.workspace.camera().offset();
        let heading = app.workspace.camera().target();
        let slid = app.workspace.tick(Duration::from_millis(50));
        drop(app.apply_viewport(slid, true, DurableChange::None));
        let camera = app.workspace.camera();
        assert!(camera.is_animating());
        assert!(started < camera.offset() && camera.offset() < heading);
        // A window that closes now opens at rest as well.
        assert_eq!(app.capture_window_view().channel_offsets[&a], heading);

        drop(app.handle_channel_ui(channel_ui::Action::Open(b)));
        assert_eq!(app.channel_places[&a].offset, heading);
        for _ in 0..2 {
            assert_eq!(app.workspace.camera().offset(), 0.0);
            assert!(!app.workspace.is_animating());
            let shown = app.workspace.tick(away);
            assert!(!shown.offset_changed);
            drop(app.apply_viewport(shown, true, DurableChange::None));
        }

        drop(app.handle_channel_ui(channel_ui::Action::Open(a)));
        assert_eq!(app.workspace.camera().offset(), heading);
        assert!(!app.workspace.is_animating());
        assert_eq!(app.workspace.focused(), Some(chosen));
        assert!(app.workspace.rests_in_view(chosen));
    }
}

/// The window or its sidebar can change width while another channel is shown.
/// The pane a channel rested on is whole again when it returns, and so it is
/// in a window that starts at the other width.
#[test]
fn a_channel_returns_to_its_pane_at_another_width() {
    for width in [500.0, 760.0, 1_500.0] {
        let (mut app, a, b, _) = offscreen_channel_focus_fixture();
        let chosen = app.workspace.order().nth(2).unwrap();
        drop(app.update(Message::FocusCard(chosen)));
        app.workspace.tick(Duration::from_secs(1));
        assert!(app.workspace.rests_in_view(chosen));
        let saved = serde_json::to_value(app.capture_window_view()).unwrap();

        drop(app.handle_channel_ui(channel_ui::Action::Open(b)));
        app.workspace.resize_viewport(width);
        drop(app.handle_channel_ui(channel_ui::Action::Open(a)));
        assert!(app.workspace.rests_in_view(chosen), "{width}");
        assert!(!app.workspace.is_animating(), "{width}");
        let returned = app.workspace.camera().offset();

        // A window that starts shows no channel until it reads its view.
        let mut next = super::super::tests::context_inspector_test_app(false);
        next.durable = app.durable.clone();
        next.sidebar_model = app.sidebar_model.clone();
        next.workspace.resize_viewport(width);
        let view = WindowView::read(saved).unwrap();
        drop(next.restore_window_view(Some(view), None));
        assert!(next.workspace.rests_in_view(chosen), "{width}");
        assert_eq!(next.workspace.camera().offset(), returned, "{width}");
    }
}

/// An earlier version moves the offsets and leaves the panes it doesn't know,
/// so those of another offset are out of date.
#[test]
fn a_place_an_earlier_version_moved_is_read_by_its_offset() {
    let (app, a, _, _) = offscreen_channel_focus_fixture();
    let mut view = app.capture_window_view();
    let kept = strip_places(&view.channel_offsets, &view.channel_places)[&a];
    assert_eq!(kept, app.workspace.resting_place());
    assert!(kept.pane.is_some());

    view.channel_offsets.insert(a, 420.0);
    let moved = strip_places(&view.channel_offsets, &view.channel_places)[&a];
    assert_eq!(
        moved,
        StripPlace {
            offset: 420.0,
            pane: None
        }
    );
}

/// With reduced motion a strip goes straight to the pane chosen in it.
#[test]
fn a_strip_slides_nowhere_with_reduced_motion() {
    let (mut app, _, _, _) = offscreen_channel_focus_fixture();
    let far = app.workspace.order().nth(4).unwrap();
    drop(app.update(Message::FocusCard(far)));
    assert!(app.workspace.is_animating());
    assert!(!app.strip_rests_at_once(false, false));
    assert!(app.strip_rests_at_once(false, true));

    drop(app.rest_strip());

    assert!(!app.workspace.is_animating());
    assert!(app.workspace.rests_in_view(far) && app.workspace.is_in_viewport(far));
    assert!(!app.strip_rests_at_once(false, true), "nothing slides");
}

/// The same for a worktree's own strip.
#[test]
fn a_worktree_left_while_its_strip_slides_returns_where_it_was_heading() {
    let mut app = super::super::tests::context_inspector_test_app(false);
    register_worktrees(&mut app, &["/a", "/b"]);
    let a = [terminal("/a"), terminal("/a"), terminal("/a")];
    app.durable = Arc::new(WorkspaceState {
        cards: vec![a[0].clone(), a[1].clone(), a[2].clone(), terminal("/b")].into(),
        focused: Some(a[0].id),
        ..WorkspaceState::default()
    });
    app.workspace.resize_viewport(1_000.0);
    drop(app.restore_worktree_scope());
    drop(app.update(Message::FocusCard(a[2].id)));
    let heading = app.workspace.camera().target();
    app.workspace.tick(Duration::from_millis(50));
    let camera = app.workspace.camera();
    assert!(camera.is_animating() && camera.offset() < heading);

    drop(app.select_worktree("/b".into(), true));
    assert_eq!(app.workspace.camera().offset(), 0.0);
    assert!(!app.workspace.is_animating());
    drop(app.select_worktree("/a".into(), true));
    assert_eq!(app.workspace.camera().offset(), heading);
    assert!(!app.workspace.is_animating());
    assert!(app.workspace.rests_in_view(a[2].id));
}

/// A strip scrolled to its start is shown there again at once, though the
/// focused pane is cut at the edge and a new strip would slide to it.
#[test]
fn a_channel_scrolled_to_its_start_returns_without_a_slide() {
    let (mut app, a, b, _) = offscreen_channel_focus_fixture();
    let cut = app.workspace.order().nth(1).unwrap();
    drop(app.update(Message::FocusCard(cut)));
    let slid = app.workspace.tick(Duration::from_secs(1));
    drop(app.apply_viewport(slid, true, DurableChange::None));
    assert!(!app.workspace.is_animating());
    // The strip reports that it arrived. Until then, its start would pass for
    // a late report of where the slide began.
    let arrived = app.workspace.camera().offset();
    app.workspace.native_scroll(arrived, 1_000.0);
    app.workspace.native_scroll(0.0, 1_000.0);
    assert_eq!(app.workspace.camera().offset(), 0.0);
    assert!(!app.workspace.rests_in_view(cut));

    drop(app.handle_channel_ui(channel_ui::Action::Open(b)));
    drop(app.handle_channel_ui(channel_ui::Action::Open(a)));
    assert_eq!(app.workspace.focused(), Some(cut));
    assert_eq!(app.workspace.camera().offset(), 0.0);
    assert!(!app.workspace.is_animating());
}

/// A pane chosen in the sidebar is simply there when its channel wasn't
/// shown. Within the channel, the strip slides to it.
#[test]
fn only_a_strip_already_shown_slides_to_the_pane_chosen() {
    let (mut app, a, b, near) = offscreen_channel_focus_fixture();
    let far = app.workspace.order().nth(4).unwrap();
    drop(app.handle_channel_ui(channel_ui::Action::Open(b)));

    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: far })));
    assert_eq!(app.durable.active_channel, Some(a));
    assert_eq!(app.workspace.focused(), Some(far));
    assert!(!app.workspace.is_animating());
    assert!(app.workspace.camera().offset() > 0.0);
    assert!(app.workspace.is_in_viewport(far) && app.workspace.rests_in_view(far));

    drop(app.update(Message::Sidebar(SidebarAction::OpenCard { card: near })));
    assert_eq!(app.workspace.focused(), Some(near));
    assert!(app.workspace.is_animating());
}
