//! Opening a channel in a workspace the size of a long-lived installation.
//!
//! The scale follows a real workspace that showed the lag: about 76 channels,
//! 45 open chats, 1,750 cards ever opened, about 3,000 worktrees and 1,850
//! shared views, most of them historical and empty. A real session writer
//! holds each saved snapshot the way it does in production.
//!
//! The timing workloads that open it are in [`measurements`], compiled only
//! with the `measurements` feature; the tests here check the workspace itself.
use super::*;
use crate::model::{ChannelId, ProjectChannel};
use crate::workspace_model::views::{Pane, Scope, View};
use std::collections::BTreeMap;

#[cfg(feature = "measurements")]
mod budget;
#[cfg(feature = "measurements")]
mod measurements;
/// Without the feature, a filter for these workloads selects this instead of
/// nothing, so a run that forgot the feature fails rather than passes empty.
#[cfg(not(feature = "measurements"))]
mod measurements {
    #[test]
    #[ignore = "the timing workloads need the cagents-ui `measurements` feature"]
    fn need_the_measurements_feature() {
        panic!("build with `--features measurements` to run these timing workloads");
    }
}

pub(super) struct Scale {
    pub worktrees: usize,
    pub channels: usize,
    pub chats: usize,
    /// Chats side by side in the first channel; every other has one.
    pub side_by_side: usize,
    pub loose_terminals: usize,
    pub closed_cards: usize,
    /// Empty shared views of worktrees visited once, beyond the channels'.
    pub historical_views: usize,
}

/// A native chat launch saves the allowlisted runtime variables of the
/// environment it started in (`fresh_native_environment`): locale, XDG and
/// display variables, the SSH agent and the like, about this many on a
/// desktop session. Terminals start from a login shell with none.
const CHAT_ENVIRONMENT: [&str; 16] = [
    "HOME",
    "PATH",
    "LANG",
    "USER",
    "LOGNAME",
    "SHELL",
    "XDG_CONFIG_HOME",
    "XDG_RUNTIME_DIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "CLAUDE_CONFIG_DIR",
];

fn recipe(directory: &Path, environment: BTreeMap<String, String>) -> LaunchRecipe {
    LaunchRecipe {
        unset_environment: Default::default(),
        program: "claude".into(),
        arguments: vec!["--model".into(), "haiku".into()],
        working_directory: directory.to_path_buf(),
        environment,
    }
}

fn chat_environment(index: usize) -> BTreeMap<String, String> {
    CHAT_ENVIRONMENT
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                format!("/home/user/.local/share/{name}-{index}"),
            )
        })
        .collect()
}

fn chat(directory: &Path, index: usize) -> CardKind {
    CardKind::Chat(crate::chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: None,
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: recipe(directory, chat_environment(index)),
            session_id: Some(uuid::Uuid::new_v4().to_string()),
            draft_model: None,
        },
        proof: None,
        terminal: None,
    })
}

pub(super) fn terminal(directory: &Path) -> CardKind {
    CardKind::Terminal(fresh_terminal_session(LaunchRecipe {
        program: "bash".into(),
        arguments: Vec::new(),
        ..recipe(directory, BTreeMap::new())
    }))
}

pub(super) fn card(title: String, kind: CardKind, existence: Existence) -> CardState {
    CardState {
        id: CardId::new(),
        generation: 0,
        title,
        width_fraction: 0.5,
        existence,
        kind,
    }
}

fn pane(card: &CardState) -> Pane {
    Pane {
        id: card.id,
        title: card.title.clone(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: card.width_fraction,
        kind: card.kind.clone(),
        scope: None,
    }
}

/// The workload app and the channels a person would click, in sidebar order.
pub(super) fn large_workspace(scale: &Scale) -> (Cagents, Vec<ChannelId>, tempfile::TempDir) {
    let mut app = super::tests::context_inspector_test_app(false);
    app.workspace.resize_viewport(1200.0);

    let projects = ["app", "api", "web", "infra"];
    let mut repositories = Vec::new();
    let mut project_ids = Vec::new();
    let mut worktree_paths = Vec::new();
    for (position, name) in projects.iter().enumerate() {
        let root = PathBuf::from(format!("/w/{name}"));
        let repository = root.join(".git");
        let mut paths = vec![root.clone()];
        let count = if position == 0 { scale.worktrees } else { 4 };
        paths.extend((1..count).map(|index| PathBuf::from(format!("/w/{name}-wt/wt-{index}"))));
        let worktrees = paths
            .iter()
            .enumerate()
            .map(|(index, path)| {
                crate::sidebar::SidebarWorktree::new(
                    crate::model::WorktreeId::new(),
                    path.clone(),
                    Some(if index == 0 {
                        "main".into()
                    } else {
                        format!("feature/wt-{index}")
                    }),
                    false,
                    false,
                    None,
                    None,
                    None,
                )
            })
            .collect();
        let id = ProjectId::new();
        app.sidebar_model.projects.push(SidebarProject::new(
            id,
            RepositoryId::new(),
            (*name).into(),
            repository.clone(),
            worktrees,
            vec![],
        ));
        app.known_worktree_roots.extend(paths.iter().cloned());
        repositories.push(repository);
        project_ids.push(id);
        worktree_paths.push(paths);
    }

    let durable = Arc::make_mut(&mut app.durable);
    durable.cards.clear();
    let mut channels = Vec::new();
    let mut views = Vec::new();
    for index in 0..scale.channels {
        let project = index % projects.len();
        let id = ChannelId::new();
        let mut members = Vec::new();
        if index < scale.chats {
            let directory = &worktree_paths[project][0];
            let beside = if index == 0 { scale.side_by_side } else { 1 };
            members.extend((0..beside).map(|place| {
                let mut conversation = card(
                    format!(
                        "Investigate scheduler failure {}",
                        index + place * scale.chats
                    ),
                    chat(directory, index + place * scale.chats),
                    Existence::Open,
                );
                if beside > 1 {
                    conversation.width_fraction = 1.0 / beside as f32;
                }
                conversation
            }));
            if index % 3 == 0 {
                members.push(card(
                    format!("cargo test {index}"),
                    terminal(directory),
                    Existence::Open,
                ));
            }
        }
        let mut view = View::empty(id);
        view.revision = 1;
        view.panes = members.iter().map(pane).collect();
        views.push(view);
        durable.channels.push(ProjectChannel {
            id,
            project_id: project_ids[project],
            title: format!("Channel {index}"),
            title_source: Default::default(),
            ordinal: index as u32 + 1,
            shared: true,
            cards: members.iter().map(|card| card.id).collect(),
            focused: members.first().map(|card| card.id),
            checkout: None,
        });
        app.workspace_model
            .channels
            .push(crate::workspace_model::ModelChannel {
                id,
                repository: repositories[project].clone(),
                title: format!("Channel {index}"),
                title_source: Default::default(),
                ordinal: index as u32 + 1,
                checkout: None,
                internal: false,
                agent_title: None,
            });
        durable.cards.extend(members);
        channels.push(id);
    }
    for index in 0..scale.loose_terminals {
        let directory = &worktree_paths[0][1 + index * 7 % (worktree_paths[0].len() - 1)];
        let state = card(
            format!("shell {index}"),
            terminal(directory),
            Existence::Open,
        );
        durable.cards.push(state);
    }
    for index in 0..scale.closed_cards {
        let paths = &worktree_paths[index % projects.len()];
        let directory = &paths[index % paths.len()];
        let kind = if index % 2 == 0 {
            chat(directory, index)
        } else {
            terminal(directory)
        };
        durable.cards.push(card(
            format!("historical {index}"),
            kind,
            Existence::Closed {
                tombstone: crate::model::Tombstone {
                    operation_id: None,
                    closed_at_unix_ms: 1,
                    reason: Some("historical pane".into()),
                },
            },
        ));
    }
    // Every worktree ever visited keeps a shared view, almost all empty.
    for (project, paths) in worktree_paths.iter().enumerate() {
        for path in paths {
            views.push(View {
                scope: Scope::Worktree {
                    repository: repositories[project].clone(),
                    path: path.clone(),
                },
                revision: 1,
                panes: Vec::new(),
                retired: Vec::new(),
                chat_pane_successions: Vec::new(),
            });
        }
    }
    views.truncate(scale.channels + scale.historical_views);
    app.workspace_model.views = views;
    app.workspace_model.identity = uuid::Uuid::new_v4();
    for view in &app.workspace_model.views {
        app.shared_views
            .initialize(view.scope.clone(), view.panes.clone());
    }

    let directory = tempfile::tempdir().unwrap();
    let (writer, _) = SessionRuntime::open(
        directory.path().join("window.sqlite3"),
        crate::model::BootId::new("channel-open-workload"),
    )
    .unwrap();
    app.session = Some(writer);
    drop(app.restore_worktree_scope());
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channels[0],
    })));
    (app, channels, directory)
}

#[test]
fn the_workload_opens_each_channel_with_its_own_panes() {
    let scale = Scale {
        worktrees: 40,
        channels: 8,
        chats: 5,
        side_by_side: 1,
        loose_terminals: 3,
        closed_cards: 30,
        historical_views: 1850,
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    for (index, channel) in channels.iter().enumerate() {
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: *channel,
        })));
        assert_eq!(app.durable.active_channel, Some(*channel));
        let expected = app
            .durable
            .channels
            .iter()
            .find(|candidate| candidate.id == *channel)
            .unwrap()
            .cards
            .clone();
        let shown = app.workspace.order().collect::<Vec<_>>();
        if index < scale.chats {
            assert_eq!(shown, expected);
        } else {
            // An empty channel gets its default pane.
            assert!(shown.len() <= 1);
        }
    }
}

/// The session writer holds the last snapshot from each save until its flush
/// settles, so a channel opened meanwhile copies the workspace. The copy
/// shares every card the switch does not change, rather than copying all of
/// them on the UI thread. (Opening an empty channel adds its default chat,
/// and leaving it removes that chat again, which moves the others along.)
#[test]
fn opening_a_channel_while_a_save_is_in_flight_copies_no_card() {
    let scale = Scale {
        worktrees: 40,
        channels: 8,
        chats: 5,
        side_by_side: 1,
        loose_terminals: 3,
        closed_cards: 30,
        historical_views: 1850,
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channels[0],
    })));
    for channel in &channels[1..] {
        let held = Arc::clone(&app.durable);
        drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
            channel_id: *channel,
        })));
        assert!(!Arc::ptr_eq(&held, &app.durable), "the switch is saved");
        let copied = app.durable.cards.copied_from(&held.cards);
        assert!(copied.is_empty(), "a channel switch copied {copied:?}");
    }
}

/// Connects every open chat in `app` to a fixture client handle and returns
/// `(target, handle)` pairs in durable card order.
pub(super) fn attach_open_chats(
    app: &mut Cagents,
) -> Vec<(chat_ui::Target, Arc<crate::chat::client::ClientHandle>)> {
    let open = app
        .durable
        .cards
        .iter()
        .filter(|card| card.existence.is_open())
        .filter_map(|card| match &card.kind {
            CardKind::Chat(session) => Some((card.id, card.generation, session.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    open.into_iter()
        .map(|(card, generation, session)| {
            let target = chat_ui::Target { card, generation };
            let visible = app.workspace.visibility(card) == Some(VisibilityClass::Visible);
            let handle = chat_ui::attach_fixture_chat_for_test(app, target, session, visible);
            (target, handle)
        })
        .collect()
}

/// Starting and stopping a hidden channeled chat takes the incremental
/// single-card `SidebarStatus` fast path and matches a full `project_workspace`
/// identically across channel chats, alongside scheduled loose chats, and with
/// a pane inspector open.
#[test]
fn incremental_sidebar_status_matches_full_projection_across_channel_scheduled_and_inspector() {
    use crate::agent::ActivityState;
    use crate::chat::client::Wake;
    let scale = Scale {
        worktrees: 20,
        channels: 10,
        chats: 6,
        side_by_side: 1,
        loose_terminals: 2,
        closed_cards: 40,
        historical_views: 10,
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channels[0],
    })));
    let chats = attach_open_chats(&mut app);
    assert!(chats.len() >= 4);
    drop(app.project_workspace(false));

    // 1. Hidden channeled chat starts and stops working.
    let (hidden_target, hidden_handle) = &chats[1];
    assert_ne!(
        app.workspace.visibility(hidden_target.card),
        Some(VisibilityClass::Visible)
    );
    let before_proj = terminal_output_tests::projections();
    let before_inc = terminal_output_tests::incremental_sidebar_refreshes();
    for state in [ActivityState::Working, ActivityState::Idle] {
        assert!(hidden_handle.observe_activity_for_test(state));
        drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
            *hidden_target,
            Wake::Activity,
        ))));
        assert_eq!(
            app.sidebar_state
                .card_activity(hidden_target.card)
                .map(|activity| activity.state),
            Some(state)
        );
        projection_oracle::assert_projected(&mut app);
    }
    assert_eq!(terminal_output_tests::projections(), before_proj);
    assert_eq!(
        terminal_output_tests::incremental_sidebar_refreshes(),
        before_inc + 2,
        "starting and stopping a hidden channeled chat must take the incremental fast path"
    );

    // 2. Hidden channeled chat starts and stops beside scheduled loose chats.
    let project = &app.sidebar_model.projects[0];
    let project_id = project.id;
    let worktree_id = project.worktrees[1].id;
    let loose_path = project.worktrees[1].path.clone();
    let loose_state = card(
        "Scheduled loose chat".into(),
        chat(&loose_path, 999),
        Existence::Open,
    );
    let CardKind::Chat(loose_session) = loose_state.kind.clone() else {
        unreachable!("loose chat card");
    };
    let loose_target = chat_ui::Target {
        card: loose_state.id,
        generation: loose_state.generation,
    };
    {
        let durable = Arc::make_mut(&mut app.durable);
        durable.cards.push(loose_state);
        durable.card_scopes.insert(loose_target.card, loose_path);
    }
    let loose_handle =
        chat_ui::attach_fixture_chat_for_test(&mut app, loose_target, loose_session, false);
    drop(app.project_workspace(false));
    let schedule = crate::chat::Schedule {
        wakeup: Some(crate::chat::Wakeup {
            at: crate::chat::now_ms().unwrap_or_default() + 30 * 60_000,
            ..Default::default()
        }),
        ..Default::default()
    };
    let _ = loose_handle.observe_activity_for_test(ActivityState::Idle);
    drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
        loose_target,
        Wake::Activity,
    ))));
    assert!(loose_handle.observe_schedule_for_test(1 << 40, schedule));
    drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
        loose_target,
        Wake::Schedule,
    ))));
    drop(app.project_workspace(false));
    let loose_row = sidebar::ChatRow::Worktree(project_id, worktree_id);
    assert!(app.sidebar_state.row_schedule(loose_row).is_some());

    let (second_hidden, second_handle) = &chats[2];
    let before_proj = terminal_output_tests::projections();
    let before_inc = terminal_output_tests::incremental_sidebar_refreshes();
    for state in [ActivityState::Working, ActivityState::Idle] {
        assert!(second_handle.observe_activity_for_test(state));
        drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
            *second_hidden,
            Wake::Activity,
        ))));
        assert!(app.sidebar_state.row_schedule(loose_row).is_some());
        projection_oracle::assert_projected(&mut app);
    }
    assert_eq!(terminal_output_tests::projections(), before_proj);
    assert_eq!(
        terminal_output_tests::incremental_sidebar_refreshes(),
        before_inc + 2,
        "starting and stopping beside scheduled loose chats must take the incremental fast path"
    );

    // 3. Hidden channeled chat starts and stops beside an open pane inspector.
    let visible_card = chats[0].0.card;
    app.open_pane_inspector_now(visible_card);
    app.owed_projection = None;
    drop(app.project_workspace(false));
    assert!(app.pane_inspectors.is_open(visible_card));

    let (third_hidden, third_handle) = &chats[3];
    let before_proj = terminal_output_tests::projections();
    let before_inc = terminal_output_tests::incremental_sidebar_refreshes();
    for state in [ActivityState::Working, ActivityState::Idle] {
        assert!(third_handle.observe_activity_for_test(state));
        drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
            *third_hidden,
            Wake::Activity,
        ))));
        projection_oracle::assert_projected(&mut app);
    }
    assert_eq!(terminal_output_tests::projections(), before_proj);
    assert_eq!(
        terminal_output_tests::incremental_sidebar_refreshes(),
        before_inc + 2,
        "starting and stopping beside an open inspector must take the incremental fast path"
    );
}

/// Coalesced `Action::Wakes` batches merge multiple hidden wakes into one
/// update and one incremental sidebar refresh while matching full projection.
#[test]
fn coalesced_wakes_batch_handles_mixed_wakes_and_matches_full_projection() {
    use crate::agent::ActivityState;
    use crate::chat::client::Wake;
    let scale = Scale {
        worktrees: 12,
        channels: 8,
        chats: 5,
        side_by_side: 1,
        loose_terminals: 1,
        closed_cards: 20,
        historical_views: 5,
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channels[0],
    })));
    let chats = attach_open_chats(&mut app);
    drop(app.project_workspace(false));

    let (obs_target, obs_handle) = &chats[1];
    let (act_a_target, act_a_handle) = &chats[2];
    let (act_b_target, act_b_handle) = &chats[3];

    assert!(obs_handle.observe_output_for_test());
    assert!(act_a_handle.observe_activity_for_test(ActivityState::Working));
    assert!(act_b_handle.observe_activity_for_test(ActivityState::Working));

    let before_proj = terminal_output_tests::projections();
    let before_inc = terminal_output_tests::incremental_sidebar_refreshes();
    drop(app.update(Message::ChatUi(chat_ui::Action::Wakes(vec![
        (*obs_target, Wake::Observed),
        (*act_a_target, Wake::Activity),
        (*act_b_target, Wake::Activity),
    ]))));
    assert!(!obs_handle.take_observed());
    assert_eq!(
        app.sidebar_state
            .card_activity(act_a_target.card)
            .map(|a| a.state),
        Some(ActivityState::Working)
    );
    assert_eq!(
        app.sidebar_state
            .card_activity(act_b_target.card)
            .map(|a| a.state),
        Some(ActivityState::Working)
    );
    assert_eq!(terminal_output_tests::projections(), before_proj);
    assert_eq!(
        terminal_output_tests::incremental_sidebar_refreshes(),
        before_inc + 1,
        "a coalesced batch of two activity wakes should refresh sidebar status once"
    );
    projection_oracle::assert_projected(&mut app);

    // Both chats return to Idle in a single coalesced batch.
    assert!(act_a_handle.observe_activity_for_test(ActivityState::Idle));
    assert!(act_b_handle.observe_activity_for_test(ActivityState::Idle));
    let before_inc = terminal_output_tests::incremental_sidebar_refreshes();
    drop(app.update(Message::ChatUi(chat_ui::Action::Wakes(vec![
        (*act_a_target, Wake::Activity),
        (*act_b_target, Wake::Activity),
    ]))));
    assert_eq!(
        app.sidebar_state
            .card_activity(act_a_target.card)
            .map(|a| a.state),
        Some(ActivityState::Idle)
    );
    assert_eq!(
        app.sidebar_state
            .card_activity(act_b_target.card)
            .map(|a| a.state),
        Some(ActivityState::Idle)
    );
    assert_eq!(
        terminal_output_tests::incremental_sidebar_refreshes(),
        before_inc + 1
    );
    projection_oracle::assert_projected(&mut app);
}

/// Steady-state `Wake::Observed` and composer keystrokes hit the hot
/// `Projection::Unchanged` postlude fast path while staying identical to a full
/// projection.
#[test]
fn hot_unchanged_postlude_matches_full_projection_on_observed_wakes_and_typing() {
    use crate::chat::client::Wake;
    let scale = Scale {
        worktrees: 12,
        channels: 6,
        chats: 4,
        side_by_side: 1,
        loose_terminals: 1,
        closed_cards: 20,
        historical_views: 5,
    };
    let (mut app, channels, _directory) = large_workspace(&scale);
    drop(app.update(Message::Sidebar(SidebarAction::OpenChannel {
        channel_id: channels[0],
    })));
    let chats = attach_open_chats(&mut app);
    drop(app.project_workspace(false));
    app.sync_pull_request_labels();
    assert!(app.refresh_ui.labels_cards_cache.is_some());

    let (visible_target, _) = &chats[0];
    let (hidden_target, hidden_handle) = &chats[1];

    let before_proj = terminal_output_tests::projections();
    for ch in ['h', 'i'] {
        assert!(hidden_handle.observe_output_for_test());
        drop(app.update(Message::ChatUi(chat_ui::Action::Wake(
            *hidden_target,
            Wake::Observed,
        ))));
        assert!(!hidden_handle.take_observed());
        drop(app.update(Message::ChatUi(chat_ui::Action::Composer(
            *visible_target,
            iced::widget::text_editor::Action::Edit(iced::widget::text_editor::Edit::Insert(ch)),
        ))));
    }
    assert_eq!(terminal_output_tests::projections(), before_proj);
    assert_eq!(
        chat_ui::composer_text_for_test(&app, visible_target.card),
        "hi"
    );
    projection_oracle::assert_projected(&mut app);
}
