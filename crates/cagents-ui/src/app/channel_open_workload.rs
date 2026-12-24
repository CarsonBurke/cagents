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
