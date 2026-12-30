fn sidebar_props(model: &SidebarModel, state: &SidebarState) -> SidebarProjectsProps {
    SidebarProjectsProps::capture(model, state, false, false)
}

fn project_list(
    model: &SidebarModel,
    state: &SidebarState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    build_project_list(&SidebarProjectsProps::capture(
        model, state, compact, modal_open,
    ))
}

fn filtered_projects<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    compact: bool,
) -> Vec<FilteredProject<'a>> {
    super::filtered_projects(
        &model.projects,
        model.project_menus(),
        &state.nav,
        state.drawn_followed_card(),
        compact,
    )
}

fn in_progress_rows<'a>(
    model: &'a SidebarModel,
    state: &SidebarState,
    compact: bool,
) -> Vec<InProgressRow<'a>> {
    super::in_progress_rows(&model.projects, &model.other_folders, &state.nav, compact)
}

fn header_selection(
    project: &SidebarProject,
    state: &SidebarState,
    selection: Option<SidebarSelection>,
) -> Option<SidebarSelection> {
    super::header_selection(project, &state.nav, state.drawn_followed_card(), selection)
}

fn project_heading_action(project: &SidebarProject, state: &SidebarState) -> Option<SidebarAction> {
    super::project_heading_action(project, state.listed_under(project))
}

fn undrawn_attention<'a>(
    state: &SidebarState,
    project: ProjectId,
    channels: impl Iterator<Item = &'a SidebarChannel>,
    cards: impl Iterator<Item = &'a SidebarCard>,
) -> AttentionSummary {
    super::undrawn_attention(&state.nav, project, channels, cards)
}

fn worktree_group_row(
    project: &SidebarProject,
    state: &SidebarState,
    compact: bool,
    modal_open: bool,
) -> Element<'static, SidebarAction> {
    super::worktree_group_row(project, &state.nav, compact, modal_open)
}

fn empty(state: &SidebarState, compact: bool, modal_open: bool) -> Element<'static, SidebarAction> {
    super::empty(&state.nav, compact, modal_open, false, false)
}

#[test]
fn the_accepted_sidebar_width_is_exactly_the_width_the_pane_renders() {
    use crate::sidebar::{SidebarMode, effective_width};
    use crate::{
        layout_metrics::{
            NAVIGATION_MAX_WIDTH as EXPANDED_WIDTH_MAX, NAVIGATION_MIN_WIDTH as EXPANDED_WIDTH_MIN,
        },
        settings::{AppSettings, SettingsError},
    };

    let with_width = |sidebar_width| AppSettings {
        sidebar_width,
        ..AppSettings::default()
    };

    // A width outside the pane's bounds used to validate and then render
    // clamped, so the file said 200 while the sidebar showed 240.
    for width in [
        EXPANDED_WIDTH_MIN - 40.0,
        EXPANDED_WIDTH_MIN - 0.5,
        EXPANDED_WIDTH_MAX + 0.5,
        f32::NAN,
    ] {
        assert!(
            matches!(
                with_width(width).validate(),
                Err(SettingsError::SidebarWidth { .. })
            ),
            "a width of {width} cannot be persisted: the pane will not render it"
        );
    }

    for width in [
        EXPANDED_WIDTH_MIN,
        AppSettings::default().sidebar_width,
        EXPANDED_WIDTH_MAX,
    ] {
        let accepted = with_width(width)
            .validate()
            .expect("a width the pane renders must validate");
        assert_eq!(
            effective_width(SidebarMode::Expanded, accepted.sidebar_width),
            width
        );
    }

    let message = SettingsError::SidebarWidth {
        min: EXPANDED_WIDTH_MIN,
        max: EXPANDED_WIDTH_MAX,
    }
    .to_string();
    assert!(
        message.contains(&EXPANDED_WIDTH_MIN.to_string())
            && message.contains(&EXPANDED_WIDTH_MAX.to_string()),
        "the rejection must quote the bounds it enforces, not a copy of them: {message}"
    );
}

#[test]
fn project_and_worktree_menu_creation_labels_match_their_scope() {
    assert_eq!(super::project_channel_command_label(None), "New channel");
    assert_eq!(
        super::project_channel_command_label(Some(crate::model::WorktreeId::new())),
        "New chat"
    );
}

#[test]
fn inspector_header_exposes_an_explicit_copy_branch_action() {
    let renderer = headless_renderer();
    let row = worktree(11, "feature/auth-fix", false);
    let mut source = source_control();
    source.key.worktree_id = row.id;
    let state = SidebarState::default();
    let actions = frame_enter_presses(
        &renderer,
        source_control_header(&state, &source, Some(&row), false, PanelView::Files, false),
    );
    assert!(actions.iter().any(|action| matches!(action,
        SidebarAction::ProjectCommand { worktree_id: Some(id), command: ProjectCommand::CopyBranch, .. } if *id == row.id)));
    assert_eq!(row.label(), row.branch.as_deref().unwrap());
}

#[test]
fn prefix_worktree_search_ranks_above_a_loose_channel_in_visible_navigation() {
    let mut project = project();
    let matching = worktree(60, "feature login", false);
    let row = SelectionRow::Worktree(project.id, matching.id);
    project.worktrees.push(matching);
    project.channels.push(SidebarChannel::new(
        ChannelId::new(),
        "Investigate task in alpha-wt-feat".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    ));
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project]);
    let mut state = expanded_worktree_state();
    state.nav.query = "feat".into();
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(rows.get(1), Some(&row));
}

#[test]
fn literal_branch_labels_preserve_prefixes_and_punctuation() {
    for branch in [
        "feature/auth-fix",
        "bugfix/auth-fix",
        "feat-z",
        "snake_case",
    ] {
        assert_eq!(
            worktree_display_name(Path::new("/repo/worktree-dir"), Some(branch), false),
            branch
        );
    }
    assert_eq!(
        worktree_display_name(
            Path::new("/repo/detached-dir"),
            Some("ignored/branch"),
            true
        ),
        "detached-dir"
    );
    assert_eq!(
        worktree_display_name(Path::new("/repo/no-branch"), None, false),
        "no-branch"
    );
}

/// Unread news of a run without an outcome marks its card, worktree and
/// project until the card is read, and never as a failure.
#[test]
fn an_unknown_outcome_marks_its_rows_until_the_card_is_read() {
    let project = project();
    let worktree = project.worktrees[0].id;
    let mut state = SidebarState::default();
    let card = CardId::new();
    state.observe_agent_update(card, project.id, worktree);
    assert!(state.set_update_concerns(BTreeMap::from([(
        card,
        crate::sidebar::UpdateConcern::Unconfirmed
    )])));
    for attention in [
        state.card_attention(card),
        state.worktree_attention(project.id, worktree),
        state.project_attention(project.id),
    ] {
        assert_eq!(attention.state(), Some(AttentionState::Unconfirmed));
        assert_eq!(attention.failed, 0);
    }
    state.acknowledge_agent_update(card, &AttentionPlacement::default());
    assert_eq!(state.card_attention(card).state(), None);
    assert_eq!(state.worktree_attention(project.id, worktree).state(), None);
    assert_eq!(state.project_attention(project.id).state(), None);
}

#[test]
fn compact_attention_keeps_failed_news_and_unread_count_beside_independent_live_activity() {
    use crate::agent::{Activity, ActivityState, Provider};
    let project = project();
    let worktree = project.worktrees[0].id;
    let mut state = SidebarState::default();
    let failed = CardId::new();
    let working = CardId::new();
    let waiting = CardId::new();
    for card in [failed, working, waiting] {
        state.observe_agent_update(card, project.id, worktree);
    }
    state.set_update_concerns(BTreeMap::from([(
        failed,
        crate::sidebar::UpdateConcern::Failed,
    )]));
    state.set_agent_activity(
        working,
        project.id,
        worktree,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    assert_eq!(
        state.card_attention(failed).state(),
        Some(AttentionState::Failed)
    );
    assert_eq!(
        state.worktree_attention(project.id, worktree).state(),
        Some(AttentionState::Failed)
    );
    assert_eq!(state.project_attention(project.id).unread, 3);
    assert_eq!(
        state.project_attention(project.id).state(),
        Some(AttentionState::Failed)
    );
    let channel = SidebarChannel::new(
        ChannelId::new(),
        "Mixed".into(),
        false,
        Some(ActivityState::Working),
        true,
        3,
        true,
        0,
    )
    .with_attention(state.project_attention(project.id));
    assert_eq!(
        channel.attention.state(),
        state.worktree_attention(project.id, worktree).state()
    );
    let names = accessible_names(
        &headless_renderer(),
        compact_project_identity(
            &project,
            false,
            false,
            &state.nav,
            Some(state.project_attention(project.id)),
            None,
        ),
    );
    assert!(
        names
            .iter()
            .any(|name| name.contains("3 unread chats") && name.contains("1 chat failed")),
        "{names:?}"
    );
    let prefix = format!("{}:", project.worktrees[0].label());
    assert!(
        names.iter().any(|name| name
            .lines()
            .any(|line| line.starts_with(&prefix) && line.contains("1 chat failed"))),
        "{names:?}"
    );
    state.set_agent_activity(
        waiting,
        project.id,
        worktree,
        Activity::new(Provider::Claude, ActivityState::Waiting),
    );
    assert_eq!(
        state.project_attention(project.id).state(),
        Some(AttentionState::Waiting)
    );
    assert_eq!(
        state.worktree_attention(project.id, worktree).state(),
        Some(AttentionState::Waiting)
    );
    state.acknowledge_agent_update(failed, &AttentionPlacement::default());
    assert_eq!(state.project_attention(project.id).failed, 0);
    assert_eq!(state.project_attention(project.id).unread, 2);
    assert_eq!(
        state.card_activity(working).unwrap().state,
        ActivityState::Working
    );
    assert_eq!(
        state.card_activity(waiting).unwrap().state,
        ActivityState::Waiting
    );
    state.clear_agent_activity(waiting);
    assert_eq!(
        state.project_attention(project.id).state(),
        Some(AttentionState::Working)
    );
    // A usage limit stops the working agent: it no longer counts as
    // working, and a later activity report does not lift the limit.
    state.set_card_limited(working, true);
    let limited = state.worktree_attention(project.id, worktree);
    assert_eq!(limited.state(), Some(AttentionState::Limited));
    assert_eq!((limited.working, limited.limited), (0, 1));
    assert_eq!(state.project_attention(project.id).limited, 1);
    state.set_agent_activity(
        working,
        project.id,
        worktree,
        Activity::new(Provider::Claude, ActivityState::Idle),
    );
    assert_eq!(state.project_attention(project.id).limited, 1);
    state.set_card_limited(working, false);
    assert_eq!(state.project_attention(project.id).limited, 0);
    state.set_card_limited(working, true);
    state.clear_agent_activity(working);
    assert_eq!(state.project_attention(project.id).limited, 0);
    state.set_card_limited(working, true);
    assert_eq!(
        state.project_attention(project.id).limited,
        0,
        "a pane reporting no activity has no agent to stop"
    );
    state.set_agent_activity(
        working,
        project.id,
        worktree,
        Activity::new(Provider::Claude, ActivityState::Working),
    );
    state.restore_unread_updates(BTreeMap::from([(working, Some((project.id, worktree)))]));
    assert_eq!(state.worktree_attention(project.id, worktree).unread, 1);
    assert_eq!(state.project_attention(project.id).unread, 1);
}

fn compact_attention_terminal(id: CardId) -> crate::model::CardState {
    let launch = crate::model::LaunchRecipe::shell("/repo".into()).unwrap();
    crate::model::CardState {
        id,
        generation: 0,
        title: "Agent".into(),
        width_fraction: 0.5,
        existence: crate::model::Existence::Open,
        kind: crate::model::CardKind::Terminal(crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            launch: launch.clone(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        }),
    }
}

/// A chat is told of on its channel's project, through any open pane of its
/// conversation; on no row when channels of two projects hold it or two rows
/// share its checkout; and not at all once its own pane closes.
#[test]
fn a_chat_is_placed_by_its_whole_conversation() {
    use crate::model::{CardKind, Existence, ProjectChannel, Tombstone, WorkspaceState};

    let closed = || Existence::Closed {
        tombstone: Tombstone {
            operation_id: None,
            closed_at_unix_ms: 0,
            reason: None,
        },
    };
    let first = project();
    let mut second = project();
    second.id = project_id(99);
    let terminal = compact_attention_terminal(CardId::new());
    let CardKind::Terminal(session) = &terminal.kind else {
        unreachable!("the card holds a terminal");
    };
    let mut chat = terminal.clone();
    chat.id = CardId::new();
    chat.kind = CardKind::Chat(crate::chat::Session {
        id: session.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: session.launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    // Each holds the conversation's terminal rather than its chat.
    let channel = |project: ProjectId| ProjectChannel {
        id: ChannelId::new(),
        project_id: project,
        title: "Tokens".into(),
        title_source: Default::default(),
        ordinal: 0,
        shared: false,
        cards: vec![terminal.id],
        focused: None,
        checkout: None,
    };
    let state = SidebarState::default();
    let told = |durable: &WorkspaceState, projects: &[SidebarProject]| {
        state
            .chat_rows(&ChatPlaces::new(durable, projects), [(chat.id, ())])
            .into_keys()
            .collect::<Vec<_>>()
    };
    let mut durable = WorkspaceState {
        cards: vec![terminal.clone(), chat.clone()].into(),
        channels: vec![channel(first.id)],
        ..Default::default()
    };
    let linked = &first.worktrees[1];
    durable.card_scopes.insert(chat.id, linked.path.clone());
    let alone = [first.clone()];
    let both = [first.clone(), second.clone()];
    assert_eq!(told(&durable, &alone), vec![ChatRow::Project(first.id)]);
    durable.channels.push(channel(second.id));
    assert!(told(&durable, &alone).is_empty(), "two projects hold it");

    // A closed pane keeps its conversation in no channel.
    durable.cards[0].existence = closed();
    assert_eq!(
        told(&durable, &alone),
        vec![
            ChatRow::Worktree(first.id, linked.id),
            ChatRow::Worktrees(first.id),
            ChatRow::Project(first.id),
        ]
    );
    assert!(told(&durable, &both).is_empty(), "two rows share the path");

    durable.cards[1].existence = closed();
    assert!(told(&durable, &alone).is_empty(), "its pane closed");
}

#[test]
fn compact_attention_projection_counts_open_logical_conversations_once_and_reuses_unchanged_metadata()
 {
    let project = project();
    let other = {
        let mut other = project.clone();
        other.id = project_id(99);
        other
    };
    let first = compact_attention_terminal(CardId::new());
    let mut alias = first.clone();
    alias.id = CardId::new();
    let mut closed = compact_attention_terminal(CardId::new());
    closed.existence = crate::model::Existence::Closed {
        tombstone: crate::model::Tombstone {
            operation_id: None,
            closed_at_unix_ms: 0,
            reason: Some("closed".into()),
        },
    };
    let channel = crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project.id,
        title: "Mixed".into(),
        ordinal: 0,
        shared: false,
        cards: vec![first.id, alias.id, closed.id],
        focused: None,
        checkout: None,
    };
    let mut durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![first.clone(), alias.clone(), closed.clone()].into(),
        channels: vec![channel],
        ..Default::default()
    });
    let mut state = SidebarState::default();
    for card in [first.id, alias.id, closed.id] {
        state.observe_card_update(card);
    }
    state.set_update_concerns(BTreeMap::from([(
        first.id,
        crate::sidebar::UpdateConcern::Failed,
    )]));
    let projects = vec![project.clone(), other.clone()];
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project.id).unread, 1);
    assert_eq!(state.project_attention(project.id).failed, 1);
    let rebuilt = state.attention_projection_rebuilds;
    for _ in 0..20 {
        state.refresh_attention_projection(&durable, &projects);
    }
    assert_eq!(state.attention_projection_rebuilds, rebuilt);
    state.acknowledge_agent_update(first.id, &AttentionPlacement::default());
    state.acknowledge_agent_update(alias.id, &AttentionPlacement::default());
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project.id).unread, 0);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    state.observe_card_update(first.id);
    Arc::make_mut(&mut durable).channels[0].project_id = other.id;
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project.id).unread, 0);
    assert_eq!(state.project_attention(other.id).unread, 1);
    // Conflicting logical conversation filing is unavailable, not first-project routing.
    let mut conflict = durable.channels[0].clone();
    conflict.id = ChannelId::new();
    conflict.project_id = project.id;
    Arc::make_mut(&mut durable).channels.push(conflict);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(other.id).unread, 0);
    assert_eq!(state.project_attention(project.id).unread, 0);
}

/// A project header shows the news none of its drawn rows does. A channel
/// can show a conversation its project does not count, one also open in
/// another project, and taking that off the project's count hid the
/// project's own news, here an unread reply in no row at all (#3558).
#[test]
fn a_channels_news_from_elsewhere_does_not_hide_its_projects_own_on_the_header() {
    let project = project();
    let mut other = project.clone();
    other.id = project_id(99);
    other.worktrees = vec![worktree(4, "elsewhere", false)].into();
    let root = compact_attention_terminal(CardId::new());
    let shared = compact_attention_terminal(CardId::new());
    let mut alias = shared.clone();
    alias.id = CardId::new();
    let channel = |project: ProjectId, card: CardId| crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project,
        title: "Shared".into(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: None,
        checkout: None,
    };
    let here = channel(project.id, shared.id);
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![root.clone(), shared.clone(), alias.clone()].into(),
        card_scopes: std::collections::HashMap::from([(
            root.id,
            project.worktrees[0].path.clone(),
        )])
        .into(),
        channels: vec![here.clone(), channel(other.id, alias.id)],
        ..Default::default()
    });
    let mut state = SidebarState::default();
    for card in [root.id, shared.id, alias.id] {
        state.observe_card_update(card);
    }
    state.refresh_attention_projection(&durable, &[project.clone(), other]);
    assert_eq!(
        state.project_attention(project.id).unread,
        1,
        "the root's own"
    );
    // The channel's row shows the conversation it holds, as the app builds it.
    let row = SidebarChannel::new(here.id, here.title, false, None, true, 1, true, 0)
        .with_attention(AttentionSummary::card(None, true, None));
    assert_eq!(
        undrawn_attention(
            &state,
            project.id,
            std::iter::once(&row),
            std::iter::empty()
        )
        .unread,
        1
    );
}

/// A conversation open in two of a project's channels shows on both rows
/// but counts once for the project, so it comes off the header once and
/// leaves the project's own news there (#3558).
#[test]
fn a_conversation_in_two_channels_comes_off_its_projects_header_once() {
    let project = project();
    let root = compact_attention_terminal(CardId::new());
    let shared = compact_attention_terminal(CardId::new());
    let mut alias = shared.clone();
    alias.id = CardId::new();
    let channel = |card: CardId| crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project.id,
        title: "Shared".into(),
        ordinal: 0,
        shared: false,
        cards: vec![card],
        focused: None,
        checkout: None,
    };
    let (first, second) = (channel(shared.id), channel(alias.id));
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![root.clone(), shared.clone(), alias.clone()].into(),
        card_scopes: std::collections::HashMap::from([(
            root.id,
            project.worktrees[0].path.clone(),
        )])
        .into(),
        channels: vec![first.clone(), second.clone()],
        ..Default::default()
    });
    let mut state = SidebarState::default();
    for card in [root.id, shared.id, alias.id] {
        state.observe_card_update(card);
    }
    state.refresh_attention_projection(&durable, std::slice::from_ref(&project));
    assert_eq!(
        state.project_attention(project.id).unread,
        2,
        "the root's and the shared conversation's"
    );
    let rows = [first, second].map(|channel| {
        SidebarChannel::new(channel.id, channel.title, false, None, true, 1, true, 0)
            .with_attention(AttentionSummary::card(None, true, None))
    });
    assert_eq!(
        undrawn_attention(&state, project.id, rows.iter(), std::iter::empty()).unread,
        1,
        "the root's own"
    );
}

#[test]
fn attention_cache_survives_workspace_edits_the_fold_does_not_read() {
    let projects = vec![project()];
    let project = projects[0].id;
    let first = projects[0].worktrees[0].clone();
    let second = projects[0].worktrees[1].clone();
    let card = compact_attention_terminal(CardId::new());
    let other = compact_attention_terminal(CardId::new());
    let third = compact_attention_terminal(CardId::new());
    let mut durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: std::collections::HashMap::from([(card.id, first.path.clone())]).into(),
        cards: vec![card.clone(), other.clone(), third.clone()].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.observe_card_update(card.id);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.worktree_attention(project, first.id).unread, 1);
    let rebuilt = state.attention_projection_rebuilds;

    // Focus, titles, drafts and the active checkout are not attention's.
    let edits: [fn(&mut crate::model::WorkspaceState, CardId); 4] = [
        |durable, card| durable.focused = Some(card),
        |durable, _| {
            durable
                .cards
                .iter_mut()
                .for_each(|card| card.title = "Renamed".into())
        },
        |durable, card| {
            durable.chat_drafts.insert(card, "unsent".into());
        },
        |durable, _| durable.active_worktree = Some("/elsewhere".into()),
    ];
    for edit in edits {
        let before = Arc::clone(&durable);
        edit(Arc::make_mut(&mut durable), card.id);
        assert!(
            !Arc::ptr_eq(&before, &durable),
            "the edit moves the workspace"
        );
        state.refresh_attention_projection(&durable, &projects);
        assert_eq!(state.attention_projection_rebuilds, rebuilt);
        assert_eq!(state.worktree_attention(project, first.id).unread, 1);
    }

    // A new scope files the card elsewhere.
    Arc::make_mut(&mut durable)
        .card_scopes
        .insert(card.id, second.path.clone());
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    assert_eq!(state.worktree_attention(project, first.id).unread, 0);
    assert_eq!(state.worktree_attention(project, second.id).unread, 1);

    // Joining a channel takes the card off its checkout's row.
    Arc::make_mut(&mut durable)
        .channels
        .push(crate::model::ProjectChannel {
            title_source: Default::default(),
            id: ChannelId::new(),
            project_id: project,
            title: "Channel".into(),
            ordinal: 0,
            checkout: None,
            shared: false,
            cards: vec![card.id],
            focused: None,
        });
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 2);
    assert_eq!(state.worktree_attention(project, second.id).unread, 0);
    assert_eq!(state.project_attention(project).unread, 1);

    // Reordering channels or their strips leaves filing intact.
    let durable_edit = Arc::make_mut(&mut durable);
    let mut second_channel = durable_edit.channels[0].clone();
    second_channel.id = ChannelId::new();
    second_channel.cards = vec![third.id];
    durable_edit.channels.push(second_channel);
    durable_edit.channels[0].cards.push(other.id);
    state.refresh_attention_projection(&durable, &projects);
    let rebuilt = state.attention_projection_rebuilds;
    let durable_edit = Arc::make_mut(&mut durable);
    durable_edit.channels[0].cards.reverse();
    durable_edit.channels.reverse();
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt);
    assert_eq!(state.project_attention(project).unread, 1);

    // A card that closes takes its attention with it.
    Arc::make_mut(&mut durable).channels.clear();
    state.refresh_attention_projection(&durable, &projects);
    let rebuilt = state.attention_projection_rebuilds;
    Arc::make_mut(&mut durable)
        .cards
        .iter_mut()
        .for_each(|open| {
            if open.id == card.id {
                open.existence = crate::model::Existence::Closed {
                    tombstone: crate::model::Tombstone {
                        operation_id: None,
                        closed_at_unix_ms: 0,
                        reason: Some("closed".into()),
                    },
                };
            }
        });
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    assert_eq!(state.project_attention(project).unread, 0);
}

#[test]
fn attention_cache_refolds_when_kept_pane_rows_go() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = model.projects[0].id;
    let worktree = model.projects[0].worktrees[1].id;
    let card = compact_attention_terminal(CardId::new());
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![card.clone()].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    observe_unknown_outcome(&mut state, card.id, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, card.id, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        state.pane_cards().collect::<Vec<_>>(),
        vec![card.id],
        "the read pane keeps its row"
    );
    // Leaving the filter forgets the kept row. Nothing else places a pane
    // with no scope and nothing to show in the project, so its row leaves it,
    // though neither attention nor the workspace changed.
    let rebuilt = state.attention_projection_rebuilds;
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    assert!(model.projects[0].panes.is_empty());
    assert_eq!(model.other_folders[0].id, card.id);
}

#[test]
fn attention_cache_refiles_unchanged_workspace_when_root_inventory_changes() {
    let mut projects = vec![project()];
    let project = projects[0].id;
    let original = projects[0].worktrees[1].clone();
    let card = compact_attention_terminal(CardId::new());
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: std::collections::HashMap::from([(card.id, original.path.clone())]).into(),
        cards: vec![card.clone()].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.observe_card_update(card.id);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.worktree_attention(project, original.id).unread, 1);
    let rebuilt = state.attention_projection_rebuilds;
    projects[0].name = "Display metadata changed".into();
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt);

    projects[0].worktrees[1].path = "/different-root".into();
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    projects[0].worktrees[1].path = original.path.clone();
    let replacement = WorktreeId::new();
    projects[0].worktrees[1].id = replacement;
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.worktree_attention(project, original.id).unread, 0);
    assert_eq!(state.worktree_attention(project, replacement).unread, 1);

    let rebuilt = state.attention_projection_rebuilds;
    projects[0].worktrees.swap(0, 1);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    assert_eq!(state.worktree_attention(project, replacement).unread, 1);
    let removed = projects[0].worktrees.remove(0);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    projects[0].worktrees.insert(0, removed);
    let renamed_project = project_id(98);
    projects[0].id = renamed_project;
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    assert_eq!(
        state
            .worktree_attention(renamed_project, replacement)
            .unread,
        1
    );

    let mut unrelated = projects[0].clone();
    unrelated.id = project_id(99);
    unrelated.worktrees.clear();
    projects.push(unrelated);
    state.refresh_attention_projection(&durable, &projects);
    let rebuilt = state.attention_projection_rebuilds;
    projects.swap(0, 1);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt + 1);
    assert_eq!(state.project_attention(renamed_project).unread, 1);
    projects.pop();
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(renamed_project).unread, 0);
}

#[test]
fn attention_cache_tracks_folder_binding_without_a_new_workspace() {
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let project = folder.id;
    let root = folder.repository.clone();
    let card = compact_attention_terminal(CardId::new());
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: std::collections::HashMap::from([(card.id, root.clone())]).into(),
        cards: vec![card.clone()].into(),
        ..Default::default()
    });
    let mut projects = vec![folder];
    let mut state = SidebarState::default();
    state.observe_card_update(card.id);
    state.refresh_attention_projection(&durable, &projects);
    let folder_worktree = WorktreeId::from_uuid(project.as_uuid());
    assert_eq!(state.worktree_attention(project, folder_worktree).unread, 1);

    projects[0].repository = "/different-folder".into();
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    projects[0].repository = root;
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.worktree_attention(project, folder_worktree).unread, 1);
    projects[0].kind = ProjectKind::Git;
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    projects[0].kind = ProjectKind::Folder;
    projects[0].id = project_id(99);
    state.refresh_attention_projection(&durable, &projects);
    assert_eq!(state.project_attention(project).unread, 0);
    assert_eq!(
        state
            .worktree_attention(
                project_id(99),
                WorktreeId::from_uuid(project_id(99).as_uuid())
            )
            .unread,
        1
    );
}

/// A channel's pane keeps the scope of the checkout its agent runs in,
/// usually the repository's main worktree, but only its channel row shows,
/// opens and reads it. Its news must not also put a bell on that
/// worktree's row, where nothing under the row could clear it.
#[test]
fn channel_pane_attention_stays_off_the_worktree_it_runs_in() {
    let project = project();
    let main = project.worktrees[0].clone();
    let scoped = compact_attention_terminal(CardId::new());
    let remembered = compact_attention_terminal(CardId::new());
    let unchanneled = compact_attention_terminal(CardId::new());
    let channel = crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: project.id,
        title: "Channel".into(),
        ordinal: 0,
        shared: false,
        cards: vec![scoped.id, remembered.id],
        focused: None,
        checkout: None,
    };
    let channel_only = Arc::new(crate::model::WorkspaceState {
        cards: vec![scoped.clone(), remembered.clone()].into(),
        channels: vec![channel.clone()],
        card_scopes: std::collections::HashMap::from([(scoped.id, main.path.clone())]).into(),
        ..Default::default()
    });
    let projects = vec![project.clone()];
    let mut state = SidebarState::default();
    state.observe_card_update(scoped.id);
    // An owner recorded before the pane joined the channel is stale too.
    state.observe_agent_update(remembered.id, project.id, main.id);
    state.refresh_attention_projection(&channel_only, &projects);
    assert_eq!(state.project_attention(project.id).unread, 2);
    assert_eq!(
        state.worktree_attention(project.id, main.id),
        AttentionSummary::default()
    );

    // A pane in no channel is listed under its worktree, so it counts.
    let with_unchanneled = Arc::new(crate::model::WorkspaceState {
        cards: vec![scoped, remembered, unchanneled.clone()].into(),
        card_scopes: std::collections::HashMap::from([(unchanneled.id, main.path.clone())]).into(),
        channels: vec![channel],
        ..Default::default()
    });
    state.observe_card_update(unchanneled.id);
    state.refresh_attention_projection(&with_unchanneled, &projects);
    assert_eq!(state.project_attention(project.id).unread, 3);
    assert_eq!(state.worktree_attention(project.id, main.id).unread, 1);
}

fn relocated_attention_model(
    count: usize,
) -> (SidebarModel, Arc<crate::model::WorkspaceState>, Vec<CardId>) {
    let mut project = project();
    if count > 1 {
        project
            .worktrees
            .push(worktree(90, "second-current", false));
    }
    let cards: Vec<_> = (0..count)
        .map(|_| compact_attention_terminal(CardId::new()))
        .collect();
    let ids = cards.iter().map(|card| card.id).collect();
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: cards
            .iter()
            .enumerate()
            .map(|(index, card)| (card.id, project.worktrees[index + 1].path.clone()))
            .collect(),
        cards: cards.into(),
        ..Default::default()
    });
    (
        SidebarModel::ready(SidebarMode::Expanded, vec![project]),
        durable,
        ids,
    )
}

/// Projects attention as the app does: counts first, then the pane rows
/// those counts give, titled from the durable cards.
fn refresh_attention(
    state: &mut SidebarState,
    model: &mut SidebarModel,
    durable: &Arc<crate::model::WorkspaceState>,
) {
    state.refresh_attention_projection(durable, &model.projects);
    let title = |id| {
        durable
            .cards
            .iter()
            .find(|card| card.id == id)
            .map(|card| card.title.as_str())
    };
    let stale = model.stale_panes(state, title);
    model.set_panes(state, &stale, |id| title(id).map(str::to_owned));
    assert!(
        model.stale_panes(state, title).is_empty(),
        "rebuilt rows match the projection they were built from"
    );
}

#[test]
fn attention_reads_keep_current_projected_rows_across_a_batch() {
    use crate::agent::{Activity, ActivityState, Provider};
    let (mut model, durable, cards) = relocated_attention_model(2);
    let project = model.projects[0].id;
    let historical = model.projects[0].worktrees[0].id;
    let rows: Vec<_> = cards.iter().copied().map(SelectionRow::Card).collect();
    let expected = rows
        .iter()
        .map(|row| (*row, Listing::Read))
        .collect::<BTreeMap<_, _>>();
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for &card in &cards {
        observe_unknown_outcome(&mut state, card, project, historical);
    }
    refresh_attention(&mut state, &mut model, &durable);
    let listed = visible_selection_rows(&model, &state, false);
    assert_eq!(
        listed,
        [vec![SelectionRow::Project(project)], rows.clone()].concat(),
        "each pane has a row of its own, and no checkout does"
    );
    let placement = AttentionPlacement {
        channels: Vec::new(),
        listed: &listed,
    };
    for &card in &cards {
        state.acknowledge_agent_update(card, &placement);
    }
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.nav.retained_attention, expected.clone());
    assert_eq!(visible_selection_rows(&model, &state, false), listed);
    let first = &model.projects[0].panes[0];
    assert_eq!(state.card_listing(first), Listing::Read);

    // A later answered wait keeps the stronger evidence that it was read.
    let activity = |state| Activity::new(Provider::Codex, state);
    state.set_agent_activity(
        cards[0],
        project,
        historical,
        activity(ActivityState::Waiting),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let listed = visible_selection_rows(&model, &state, false);
    state.settle_waiting_agent(
        cards[0],
        &AttentionPlacement {
            channels: Vec::new(),
            listed: &listed,
        },
    );
    state.set_agent_activity(
        cards[0],
        project,
        historical,
        activity(ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let first = &model.projects[0].panes[0];
    assert_eq!(state.card_listing(first), Listing::Read);
    assert_eq!(state.nav.retained_attention, expected.clone());
}

#[test]
fn attention_settles_current_projected_waits_only_when_drawn() {
    use crate::agent::{Activity, ActivityState, Provider};
    for hidden in [false, true] {
        let (mut model, durable, cards) = relocated_attention_model(1);
        let project = model.projects[0].id;
        let historical = model.projects[0].worktrees[0].id;
        let row = SelectionRow::Card(cards[0]);
        let activity = |state| Activity::new(Provider::Codex, state);
        let mut state = expanded_worktree_state();
        state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
        state.set_agent_activity(
            cards[0],
            project,
            historical,
            activity(ActivityState::Waiting),
        );
        refresh_attention(&mut state, &mut model, &durable);
        if hidden {
            state.apply(&SidebarAction::ToggleProject(project));
        }
        let listed = visible_selection_rows(&model, &state, false);
        assert_eq!(listed.contains(&row), !hidden);
        let placement = AttentionPlacement {
            channels: Vec::new(),
            listed: &listed,
        };
        state.settle_waiting_agent(cards[0], &placement);
        state.set_agent_activity(
            cards[0],
            project,
            historical,
            activity(ActivityState::Working),
        );
        refresh_attention(&mut state, &mut model, &durable);
        assert_eq!(
            state.nav.retained_attention.get(&row),
            (!hidden).then_some(&Listing::Handled)
        );
        assert!(
            state
                .nav
                .retained_attention
                .keys()
                .all(|row| matches!(row, SelectionRow::Card(_)))
        );
    }
    // An unread row hidden under that same disclosure was not seen either.
    let (mut model, durable, cards) = relocated_attention_model(1);
    let mut state = expanded_worktree_state();
    let project = model.projects[0].id;
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.observe_agent_update(cards[0], project, model.projects[0].worktrees[0].id);
    refresh_attention(&mut state, &mut model, &durable);
    state.apply(&SidebarAction::ToggleProject(project));
    let listed = visible_selection_rows(&model, &state, false);
    state.acknowledge_agent_update(
        cards[0],
        &AttentionPlacement {
            channels: Vec::new(),
            listed: &listed,
        },
    );
    assert!(state.nav.retained_attention.is_empty());
}

/// Two cards of one conversation are one pane row, whichever card the
/// read arrives through, and a conversation split across checkouts names
/// none of them rather than guessing.
#[test]
fn attention_lists_one_pane_row_per_conversation() {
    let (mut model, mut durable, cards) = relocated_attention_model(2);
    let project = model.projects[0].id;
    let historical = model.projects[0].worktrees[0].id;
    let mut alias = durable.cards[0].clone();
    alias.id = CardId::new();
    let workspace = Arc::make_mut(&mut durable);
    workspace
        .card_scopes
        .insert(alias.id, model.projects[0].worktrees[0].path.clone());
    workspace.cards.push(alias.clone());
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for card in [cards[0], cards[1], alias.id] {
        observe_unknown_outcome(&mut state, card, project, historical);
    }
    refresh_attention(&mut state, &mut model, &durable);
    let listed = visible_selection_rows(&model, &state, false);
    assert_eq!(
        listed,
        vec![
            SelectionRow::Project(project),
            SelectionRow::Card(cards[1]),
            SelectionRow::Card(cards[0]),
        ],
        "the split conversation has no checkout, so it sorts last"
    );
    let split = model.projects[0]
        .panes
        .iter()
        .find(|card| card.id == cards[0])
        .unwrap();
    assert_eq!(split.worktree, None);
    assert_eq!(split.checkout(&model.projects[0]), None);
    state.acknowledge_agent_update(
        alias.id,
        &AttentionPlacement {
            channels: Vec::new(),
            listed: &listed,
        },
    );
    assert_eq!(
        state.nav.retained_attention,
        BTreeMap::from([(SelectionRow::Card(cards[0]), Listing::Read)]),
        "reading through the alias keeps the chat's row"
    );
}

/// The pane workspace focus names is drawn as the current row, through
/// any card of its conversation, in place of its project header; the
/// keyboard order holds that row, and once it leaves the list no row is
/// drawn as current.
#[test]
fn attention_draws_the_focused_panes_row_as_current() {
    let (mut model, mut durable, cards) = relocated_attention_model(2);
    let project = model.projects[0].id;
    let historical = model.projects[0].worktrees[0].id;
    let mut alias = durable.cards[1].clone();
    alias.id = CardId::new();
    let workspace = Arc::make_mut(&mut durable);
    workspace
        .card_scopes
        .insert(alias.id, model.projects[0].worktrees[2].path.clone());
    workspace.cards.push(alias.clone());
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for card in [cards[0], cards[1]] {
        observe_unknown_outcome(&mut state, card, project, historical);
    }
    refresh_attention(&mut state, &mut model, &durable);
    let worktree = SidebarSelection::Worktree {
        project_id: project,
        worktree_id: historical,
    };
    let current = |model: &SidebarModel, state: &SidebarState| {
        model.projects[0]
            .panes
            .iter()
            .filter(|card| state.follows_card(card))
            .map(|card| card.id)
            .collect::<Vec<_>>()
    };
    assert!(current(&model, &state).is_empty());
    assert_eq!(
        header_selection(&model.projects[0], &state, Some(worktree)),
        Some(worktree)
    );

    let unfollowed = sidebar_props(&model, &state);
    state.follow_card(Some(alias.id));
    assert_eq!(
        current(&model, &state),
        vec![cards[1]],
        "the alias's conversation row is current"
    );
    let followed = sidebar_props(&model, &state);
    assert_ne!(unfollowed, followed, "it redraws");
    state.follow_card(Some(cards[1]));
    assert_eq!(
        followed,
        sidebar_props(&model, &state),
        "another card of the same row redraws nothing"
    );
    assert_eq!(
        header_selection(&model.projects[0], &state, Some(worktree)),
        None,
        "the row stands in for its project header"
    );
    // The highlight and the keyboard agree on where the user is.
    // The keyboard order holds the current row itself, not its alias,
    // so arrows from it reach the rows drawn beside it.
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(project),
            SelectionRow::Card(cards[0]),
            SelectionRow::Card(cards[1]),
        ]
    );

    // Read and hidden, the row leaves the list and takes the highlight.
    read(&mut state, &model, cards[1], Vec::new());
    state.apply(&SidebarAction::HideReadAttention);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(!visible_selection_rows(&model, &state, false).contains(&SelectionRow::Card(cards[1])));
    assert!(
        filtered_projects(&model, &state, false)
            .into_iter()
            .flat_map(|project| project.cards)
            .chain(
                in_progress_rows(&model, &state, false)
                    .into_iter()
                    .filter_map(|row| match row.item {
                        InProgressItem::Card(card) => Some(card),
                        InProgressItem::Channel(_) => None,
                    })
            )
            .all(|card| !state.follows_card(card)),
        "no drawn row is current"
    );
    // Only the rail draws a checkout's selection on its project, as the
    // place focus is; the expanded header shows only its own.
    assert_eq!(
        header_selection(&model.projects[0], &state, Some(worktree)),
        Some(worktree)
    );
}

#[test]
fn compact_project_identity_and_waiting_badge_are_deterministic() {
    assert_eq!(project_identity("Alpha"), project_identity("Alpha"));
    let first = project_identity("Alpha");
    let second = project_identity("Atlas");
    assert_ne!(first.0, second.0);
    assert_ne!(first.1, second.1);
    let project = project();
    let mut state = SidebarState::default();
    state.set_agent_activity(
        CardId::new(),
        project.id,
        project.worktrees[0].id,
        crate::agent::Activity::new(
            crate::agent::Provider::Codex,
            crate::agent::ActivityState::Waiting,
        ),
    );
    let attention = state.project_attention(project.id);
    let (activity, unread) = (attention.activity(), attention.unread != 0);
    assert_eq!(activity, Some(crate::agent::ActivityState::Waiting));
    assert!(
        attention_indicator::<SidebarAction>(AttentionSummary::card(activity, unread, None))
            .is_some()
    );
    let renderer = headless_renderer();
    let names = accessible_names(
        &renderer,
        compact_project_identity(
            &project,
            true,
            false,
            &state.nav,
            Some(state.project_attention(project.id)),
            None,
        ),
    );
    assert!(
        names.iter().any(|name| name.contains(&project.name)
            && name.contains(&format!(
                "\n{}: no changes, 1 agent waiting for your input\n",
                project.worktrees[0].label()
            ))
            && name.ends_with("\n1 agent waiting for your input")),
        "{names:?}"
    );
}

#[test]
fn compact_project_initials_paint_bright_inside_the_colored_chip() {
    use cosmic::iced::{
        Color, Rectangle,
        advanced::{
            mouse,
            renderer::{Headless, Style},
        },
    };

    for theme in [cosmic::Theme::light(), cosmic::Theme::dark()] {
        for name in ["Alpha", "Atlas", "Beta", "Gamma"] {
            let mut project = project();
            project.name = name.into();
            project.avatar = None;
            let mut renderer = headless_renderer();
            // No selected outline or hover: bright ink inside the chip
            // must come from its actual initials, not a white border.
            let mut element = compact_project_identity(
                &project,
                false,
                false,
                &NavigationListState::default(),
                Some(AttentionSummary::default()),
                None,
            );
            let mut tree = Tree::new(&element);
            let viewport = Rectangle::with_size(Size::new(COMPACT_WIDTH, WORKTREE_ROW_HEIGHT));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            element.as_widget().draw(
                &tree,
                &mut renderer,
                &theme,
                &Style::default(),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &viewport,
            );
            let width = COMPACT_WIDTH as usize;
            let pixels = renderer.screenshot(
                Size::new(width as u32, WORKTREE_ROW_HEIGHT as u32),
                1.0,
                Color::BLACK,
            );
            let background = project_identity(name).1.into_rgba8();
            let chip: Vec<_> = pixels
                .chunks_exact(4)
                .enumerate()
                .filter(|(_, pixel)| {
                    pixel
                        .iter()
                        .zip(background)
                        .all(|(a, b)| a.abs_diff(b) <= 1)
                })
                .map(|(index, _)| (index % width, index / width))
                .collect();
            assert!(
                !chip.is_empty(),
                "missing actual chip background for {name}"
            );
            let left = chip.iter().map(|(x, _)| *x).min().unwrap();
            let right = chip.iter().map(|(x, _)| *x).max().unwrap();
            let top = chip.iter().map(|(_, y)| *y).min().unwrap();
            let bottom = chip.iter().map(|(_, y)| *y).max().unwrap();
            let bright_ink = (top + 2..bottom.saturating_sub(1))
                .flat_map(|y| (left + 2..right.saturating_sub(1)).map(move |x| (x, y)))
                .filter(|(x, y)| {
                    let offset = (y * width + x) * 4;
                    pixels[offset..offset + 3].iter().all(|value| *value >= 210)
                })
                .count();
            assert!(
                bright_ink >= 3,
                "{name} initials lack bright foreground ink"
            );
        }
    }
}

/// A highlighted label fades within the slot it is given rather than being
/// cut short to fit, and is read whole.
#[test]
fn highlighted_labels_fade_within_their_slot_and_read_whole() {
    let label = "feature/authentication-long-λ-branch";
    let natural = |query: &str| {
        let texts = drawn_texts(
            search_text(
                label,
                query,
                child_row_text_size(),
                theme::Text::Default,
                TitleWeight::Row,
            )
            .into(),
            2000.0,
        );
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].0, label);
        texts[0].1.width
    };
    // A match is set in bold, so it is a little wider, never narrower.
    assert!(natural("feat") >= natural("") - 0.5);
    for width in [55.0, 105.0, 170.0] {
        let texts = drawn_texts(
            search_label(
                label,
                "feat",
                child_row_text_size(),
                theme::Text::Default,
                TitleWeight::Row,
            ),
            width,
        );
        assert_eq!(texts.len(), 1, "{texts:?}");
        let (text, bounds) = &texts[0];
        assert_eq!(text, label, "the whole label, not a cut one");
        assert!(bounds.width <= width + 0.5, "{bounds:?} in {width}");
    }
}

#[test]
fn shuffled_unknown_projects_use_a_stable_fallback_then_durable_order() {
    let projects: Vec<_> = ["gamma", "alpha", "beta"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let mut project = project();
            project.id = project_id(index as u128 + 20);
            project.repository = PathBuf::from(format!("/repo/{name}"));
            project
        })
        .collect();
    let mut first = SidebarModel::ready(SidebarMode::Expanded, projects.clone());
    let mut second =
        SidebarModel::ready(SidebarMode::Expanded, projects.into_iter().rev().collect());
    first.apply_project_order(&[]);
    second.apply_project_order(&[]);
    assert_eq!(first.projects, second.projects);
    let order: Vec<_> = first.projects.iter().map(|project| project.id).collect();
    second.projects.rotate_left(1);
    second.apply_project_order(&order);
    assert_eq!(first.projects, second.projects);
}

#[test]
fn required_review_policy_does_not_claim_the_viewer_was_requested() {
    let mut pull_request = crate::github::fixture_pull_request(51);
    for decision in ["REVIEW_REQUIRED", "CHANGES_REQUESTED"] {
        pull_request.review_decision = Some(crate::github::RemoteValue(decision.into()));
        let row =
            super::SidebarPullRequest::from_github(crate::model::ProjectId::new(), &pull_request);
        assert!(!row.needs_review);
        assert!(!row.review_requested_again);
    }
}

use super::context_menus::RowOffers;
use super::test_support::*;
use super::*;

#[test]
fn a_project_rebuilt_from_a_fresh_load_has_a_new_pull_request_revision() {
    let id = ProjectId::new();
    let project = || {
        SidebarProject::new(
            id,
            crate::repository::RepositoryId(id.as_uuid()),
            "widgets".into(),
            "/w/widgets".into(),
            Vec::new(),
            Vec::new(),
        )
    };
    let (loaded, reloaded) = (project(), project());
    assert_ne!(
        loaded.pull_requests_revision(),
        reloaded.pull_requests_revision(),
        "an index built from the first must see the second as new"
    );
    assert_eq!(loaded, reloaded, "the revision is not part of the project");
}
use crate::{
    github::RemoteValue,
    repository::{ChangeArea, ChangeKind, ChangedPath, RepoPath, WorkingFiles, WorktreeLock},
};
use cosmic::iced::{
    Rectangle, Size,
    advanced::{Layout, layout, widget::Tree},
};
use uuid::Uuid;

#[test]
fn navigation_cache_invalidates_attention_query_and_disclosure_but_reuses_identical_views() {
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    let initial = sidebar_props(&model, &state);
    assert_eq!(initial, sidebar_props(&model.clone(), &state.clone()));
    state.apply(&SidebarAction::ToggleProject(project_id(1)));
    let collapsed = sidebar_props(&model, &state);
    assert_ne!(initial, collapsed);
    state.nav.query = "fix".into();
    let searched = sidebar_props(&model, &state);
    assert_ne!(collapsed, searched);
    state.observe_agent_update(
        CardId::new(),
        project_id(1),
        WorktreeId::from_uuid(Uuid::from_u128(2)),
    );
    let attention = sidebar_props(&model, &state);
    assert_ne!(searched, attention);
    assert_eq!(attention, sidebar_props(&model, &state));
}

#[test]
fn navigation_cache_compares_projects_only_after_they_may_have_changed() {
    thread_local! {
        static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    fn build(props: &SidebarProjectsProps) -> Element<'static, SidebarAction> {
        BUILDS.with(|builds| builds.set(builds.get() + 1));
        build_project_list(props)
    }

    let comparisons = || super::PROJECT_COMPARISONS.with(std::cell::Cell::get);
    let builds = || BUILDS.with(std::cell::Cell::get);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let state = SidebarState::default();

    let start_builds = builds();
    let mut element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    let mut tree = Tree::new(&element);
    assert_eq!(builds() - start_builds, 1);

    let before = comparisons();
    for _ in 0..3 {
        element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
        tree.diff(element.as_widget_mut());
    }
    assert_eq!(comparisons(), before, "an untouched model is not compared");
    assert_eq!(builds() - start_builds, 1);

    // Borrowed for writing, changed nothing: one comparison proves it,
    // and `view_pure` adopts the incoming props so the frames after it are
    // spared another comparison.
    model.projects[0].reloading = false;
    element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    tree.diff(element.as_widget_mut());
    assert_eq!(comparisons(), before + 1);
    assert_eq!(builds() - start_builds, 1, "equal contents do not rebuild");

    element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    tree.diff(element.as_widget_mut());
    assert_eq!(
        comparisons(),
        before + 1,
        "adopted revision spares subsequent comparisons"
    );
    assert_eq!(builds() - start_builds, 1);

    // A model built anew with the same projects is still compared, never
    // mistaken for the one the subtree saw, then adopted.
    model.projects = vec![project()].into();
    element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    tree.diff(element.as_widget_mut());
    assert_eq!(comparisons(), before + 2);
    assert_eq!(builds() - start_builds, 1);

    model.projects[0].reloading = true;
    element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    tree.diff(element.as_widget_mut());
    assert_eq!(comparisons(), before + 3);
    assert_eq!(builds() - start_builds, 2, "a change is drawn");

    element = crate::retained_subtree::view_pure(sidebar_props(&model, &state), build);
    tree.diff(element.as_widget_mut());
    assert_eq!(comparisons(), before + 3);
    assert_eq!(builds() - start_builds, 2);
}

/// Agents that edit files change what state their checkouts are in, and each
/// new read of GitHub changes when its pull requests were read. The list is
/// drawn again only for what it shows of them.
#[test]
fn the_list_ignores_checkout_and_pull_request_facts_it_does_not_show() {
    use crate::settings::SidebarWorktrees;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    // Whether `edit` redraws the list with checkouts hidden, with them shown,
    // and as the rail.
    let redraws = |edit: &dyn Fn(&mut SidebarWorktree)| {
        let mut changed = model.clone();
        edit(&mut changed.projects[0].worktrees[1]);
        [
            (SidebarWorktrees::Hidden, false),
            (SidebarWorktrees::Expanded, false),
            (SidebarWorktrees::Hidden, true),
        ]
        .map(|(mode, compact)| {
            let mut state = SidebarState::default();
            state.set_sidebar_worktrees(mode);
            let props = |model| SidebarProjectsProps::capture(model, &state, compact, false);
            props(&model) != props(&changed)
        })
    };

    let edited = |worktree: &mut SidebarWorktree| {
        worktree.dirty.as_mut().expect("a read checkout").unstaged += 1;
    };
    assert_eq!(redraws(&edited), [false, true, true]);

    let pull_request = |edit: fn(&mut SidebarPullRequest)| {
        move |worktree: &mut SidebarWorktree| {
            let mut row = worktree.pull_request().expect("a pull request").clone();
            edit(&mut row);
            worktree.set_pull_request(row);
        }
    };
    let read_again = pull_request(|row| {
        row.read_at = Some(5);
        row.confirmed_at = Some(5);
    });
    assert_eq!(redraws(&read_again), [false, false, false]);
    let passes = pull_request(|row| row.checks = CheckStatus::Passing);
    assert_eq!(redraws(&passes), [false, true, true]);
    let lapses = pull_request(|row| {
        let lapsed = crate::ui_controls::Holds::at(u64::MAX, Some(1));
        row.set_holds(lapsed, lapsed, lapsed);
    });
    assert_eq!(redraws(&lapses), [false, true, true]);

    // A pane's row names its checkout by its branch, wherever it is listed.
    let renamed = |worktree: &mut SidebarWorktree| *worktree = self::worktree(3, "renamed", true);
    assert_eq!(redraws(&renamed), [true, true, true]);
}

/// A channel's mark and count come from its members, so a change in who
/// is at work redraws the list, and a refresh that finds the same members
/// does not.
#[test]
fn navigation_cache_redraws_when_a_channels_members_change() {
    use crate::agent::Provider;
    let mut project = project();
    project.channels.push(SidebarChannel::new(
        ChannelId::new(),
        "Release prep".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    ));
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project]);
    let state = SidebarState::default();
    let alone = sidebar_props(&model, &state);

    let mut members = ChannelMembers::default();
    members.add_agent(Provider::Claude, Standing::Working);
    let channel = &mut model.projects[0].channels[0];
    *channel = channel.clone().with_members(members);
    let working = sidebar_props(&model, &state);
    assert_ne!(alone, working, "an agent joining is drawn");

    let channel = &mut model.projects[0].channels[0];
    *channel = channel.clone().with_members(members);
    assert_eq!(working, sidebar_props(&model, &state));

    members.add_agent(Provider::Codex, Standing::Idle);
    let channel = &mut model.projects[0].channels[0];
    *channel = channel.clone().with_members(members);
    assert_ne!(
        working,
        sidebar_props(&model, &state),
        "a second agent is drawn"
    );
}

#[test]
fn navigation_cache_ignores_large_source_control_and_file_panel_interactions() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    let initial = sidebar_props(&model, &state);
    let initial_nav_revision = SharedRevisioned::revision(&state.nav);
    let paths: Vec<_> = (0..10_000)
        .map(|index| RepoPath::parse(format!("src/file_{index}.rs")).unwrap())
        .collect();
    let mut source = SourceControlModel::loading(main_key());
    source.files = file_rows(&paths);
    model.source_control = Some(source);
    assert_eq!(initial, sidebar_props(&model, &state));

    state.worktree_view.files_query = "file".into();
    state
        .worktree_view
        .expanded_directories
        .insert(RepoPath::parse("src").unwrap());
    state.commit_draft.message = "message".into();
    state
        .commit_draft
        .composer
        .0
        .perform(cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Insert('x'),
        ));
    state.worktree_view.changes_tab = ChangesTab::History;
    assert_eq!(initial, sidebar_props(&model, &state));
    assert_eq!(
        SharedRevisioned::revision(&state.nav),
        initial_nav_revision,
        "panel-only interactions never bump navigation state revision"
    );
    model.source_control.as_mut().unwrap().files.clear();
    assert_eq!(initial, sidebar_props(&model, &state));
}

#[test]
fn navigation_cache_tracks_active_worktree_open_panes_editors_and_project_changes() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    let mut previous = sidebar_props(&model, &state);
    state.nav.followed_worktree = Some(main_key());
    let next = sidebar_props(&model, &state);
    assert_ne!(previous, next);
    previous = next;
    state
        .nav
        .worktrees_with_panes
        .insert((main_key().project_id, main_key().worktree_id));
    let next = sidebar_props(&model, &state);
    assert_ne!(previous, next);
    previous = next;
    model.external_editors.push(SidebarEditor {
        id: "test".into(),
        name: "Test editor".into(),
        icon: "editor".into(),
    });
    let next = sidebar_props(&model, &state);
    assert_ne!(previous, next);
    previous = next;
    model.projects[0].reloading = true;
    assert_ne!(previous, sidebar_props(&model, &state));
}

/// A browser pane whose page asks something is marked until the page is
/// answered or the pane is gone.
#[test]
fn a_page_dialog_marks_its_pane_until_either_goes() {
    let (first, second) = (CardId::new(), CardId::new());
    let mut state = SidebarState::default();
    let marks = |state: &SidebarState| [first, second].map(|id| state.card_attention(id).state());
    let asks = Some(AttentionState::Question);
    assert!(state.set_page_dialogs(BTreeSet::from([first, second])));
    assert!(!state.set_page_dialogs(BTreeSet::from([first, second])));
    assert_eq!(marks(&state), [asks, asks]);
    assert!(state.set_page_dialogs(BTreeSet::from([second])));
    assert_eq!(marks(&state), [None, asks]);
    state.forget_card_attention(second);
    assert_eq!(marks(&state), [None, None]);
    assert!(!state.set_page_dialogs(BTreeSet::new()));
}

/// Verifies `SidebarProjectsProps` invalidation precision:
/// 1. Unowned card-level attention updates (e.g. `set_approval_requests` on an
///    unowned card) do not COW-clone `nav` or rebuild the list, while an owned
///    approval request updates `worktree_attention`/`raw_project_attention` and
///    invalidates props.
/// 2. Changes to `projected_attention.channels` invalidate props even when
///    project and worktree totals are unchanged (a gap the old manual
///    `NavigationSnapshot` missed).
/// 3. `reuse_workspace_inputs`, `follow_card` (when no pane rows are drawn),
///    and no-op `prune_row_selection` leave `nav`'s revision untouched.
#[test]
fn sidebar_projects_props_invalidates_approval_requests_and_channel_shares() {
    use crate::model::{ProjectChannel, WorkspaceState};

    let mut entry = project();
    let proj_id = entry.id;
    let worktree_id = entry.worktrees[0].id;
    let checkout = entry.worktrees[0].path.clone();
    let ch_a = ChannelId::from_uuid(Uuid::from_u128(901));
    let ch_b = ChannelId::from_uuid(Uuid::from_u128(902));
    entry.channels = vec![
        SidebarChannel::new(ch_a, "Alpha".into(), false, None, false, 1, true, 1),
        SidebarChannel::new(ch_b, "Beta".into(), false, None, false, 1, true, 2),
    ];
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);

    let card_unowned = CardId::new();
    let card_owned = CardId::new();
    let mut state = SidebarState::default();
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);

    // 1a. An unowned approval request does not affect any rendered sidebar row
    // and must not bump `nav`'s revision or invalidate `SidebarProjectsProps`.
    let before_approval = sidebar_props(&model, &state);
    let rev_before_unowned = SharedRevisioned::revision(&state.nav);
    assert!(state.set_approval_requests(BTreeSet::from([card_unowned])));
    assert_eq!(
        SharedRevisioned::revision(&state.nav),
        rev_before_unowned,
        "unowned approval request must not COW-clone nav"
    );
    assert_eq!(before_approval, sidebar_props(&model, &state));

    // 1b. An owned card's approval request updates worktree/project attention
    // and invalidates `SidebarProjectsProps`.
    state.observe_agent_update(card_owned, proj_id, worktree_id);
    let before_owned_approval = sidebar_props(&model, &state);
    assert!(state.set_approval_requests(BTreeSet::from([card_owned])));
    assert_ne!(
        before_owned_approval,
        sidebar_props(&model, &state),
        "owned approval request must invalidate navigation props"
    );
    assert!(state.set_approval_requests(BTreeSet::new()));
    assert_eq!(before_owned_approval, sidebar_props(&model, &state));
    state.forget_card_attention(card_owned);

    // 1c. No-op `prune_row_selection` when all selected rows stay visible must
    // not COW-clone `nav`.
    let visible = vec![SelectionRow::Channel(ch_a), SelectionRow::Channel(ch_b)];
    state.select_rows(
        SelectionRow::Channel(ch_a),
        SelectionIntent::Toggle,
        &visible,
    );
    let rev_with_selection = SharedRevisioned::revision(&state.nav);
    state.prune_row_selection(&visible);
    assert_eq!(
        SharedRevisioned::revision(&state.nav),
        rev_with_selection,
        "no-op prune_row_selection must not COW-clone nav"
    );
    state.clear_row_selection();

    // 2. Changes to `projected_attention.channels` must invalidate
    // `SidebarProjectsProps` even when `projects` and `worktrees` attention
    // maps stay identical.
    let card_id = CardId::new();
    let mut card = compact_attention_terminal(card_id);
    card.title = "Shared chat".into();
    let terminal_id = CardId::new();
    let mut terminal = compact_attention_terminal(terminal_id);
    terminal.title = "Shell".into();
    let card_scopes: std::collections::HashMap<_, _> = [(terminal_id, checkout)].into();
    let durable_in_a = Arc::new(WorkspaceState {
        card_scopes: card_scopes.clone().into(),
        cards: vec![card.clone(), terminal.clone()].into(),
        channels: vec![
            ProjectChannel {
                id: ch_a,
                project_id: proj_id,
                title: "Alpha".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                cards: vec![card_id],
                focused: None,
                checkout: None,
            },
            ProjectChannel {
                id: ch_b,
                project_id: proj_id,
                title: "Beta".into(),
                title_source: Default::default(),
                ordinal: 2,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            },
        ],
        ..Default::default()
    });
    state.observe_card_update(card_id);
    state.refresh_attention_projection(&durable_in_a, &model.projects);
    let props_in_a = sidebar_props(&model, &state);
    let nav_rev_before_reuse = SharedRevisioned::revision(&state.nav);

    // An unrelated workspace edit (changing title only) hits
    // `reuse_workspace_inputs` and updates `source: Weak` without touching
    // `nav`.
    terminal.title = "Renamed shell".into();
    let durable_unrelated = Arc::new(WorkspaceState {
        card_scopes: card_scopes.clone().into(),
        cards: vec![card.clone(), terminal.clone()].into(),
        channels: durable_in_a.channels.clone(),
        ..Default::default()
    });
    state.refresh_attention_projection(&durable_unrelated, &model.projects);
    assert_eq!(
        SharedRevisioned::revision(&state.nav),
        nav_rev_before_reuse,
        "reuse_workspace_inputs must not bump nav revision"
    );
    assert_eq!(props_in_a, sidebar_props(&model, &state));

    // `follow_card` when no pane rows are drawn (`All` + `Expanded`) must not
    // bump `nav` revision or invalidate `SidebarProjectsProps`.
    assert!(!state.draws_pane_rows());
    state.follow_card(Some(terminal_id));
    assert_eq!(
        SharedRevisioned::revision(&state.nav),
        nav_rev_before_reuse,
        "follow_card with no pane rows must not bump nav revision"
    );
    assert_eq!(props_in_a, sidebar_props(&model, &state));

    // Move the unread conversation from channel A to channel B: the project's
    // total attention and worktree attention maps are unchanged, only
    // `projected_attention.channels` changes.
    let durable_in_b = Arc::new(WorkspaceState {
        card_scopes: card_scopes.into(),
        cards: vec![card, terminal].into(),
        channels: vec![
            ProjectChannel {
                id: ch_a,
                project_id: proj_id,
                title: "Alpha".into(),
                title_source: Default::default(),
                ordinal: 1,
                shared: false,
                cards: Vec::new(),
                focused: None,
                checkout: None,
            },
            ProjectChannel {
                id: ch_b,
                project_id: proj_id,
                title: "Beta".into(),
                title_source: Default::default(),
                ordinal: 2,
                shared: false,
                cards: vec![card_id],
                focused: None,
                checkout: None,
            },
        ],
        ..Default::default()
    });
    state.refresh_attention_projection(&durable_in_b, &model.projects);
    assert_eq!(
        state.project_attention(proj_id),
        AttentionSummary::card(None, true, None),
        "project total attention is unchanged"
    );
    assert_ne!(
        props_in_a,
        sidebar_props(&model, &state),
        "projected_attention.channels change must invalidate navigation props"
    );
}

#[test]
fn search_ignores_common_ancestor_paths_and_accepts_name_abbreviations() {
    let entry = project();
    assert!(!entry.matches("repo"));
    assert!(!entry.worktrees[0].matches("repo"));
    assert!(entry.worktrees[0].matches("/repo/"));
    assert!(search_score("feature/authentication", "fauth").is_some());
    assert!(search_score("feature/authentication", "fhz").is_none());
}

#[test]
fn compact_search_mounts_matching_rows_without_open_panes_or_attention() {
    let model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    let mut state = SidebarState::default();
    let id = selection_row_focus_id(SelectionRow::Worktree(
        project_id(1),
        WorktreeId::from_uuid(Uuid::from_u128(3)),
    ));
    let quiet = project_list(&model, &state, true, false);
    assert!(Tree::new(&quiet).find(&id).is_none());
    state.nav.controls_expanded = true;
    state.nav.query = "fix".into();
    let result = project_list(&model, &state, true, false);
    assert!(
        Tree::new(&result).find(&id).is_some(),
        "a matching inactive worktree must be mounted so Search Down can focus it"
    );
}

#[test]
fn a_worktree_two_projects_list_has_a_row_in_each() {
    let worktree = WorktreeId::from_uuid(Uuid::from_u128(3));
    assert_ne!(
        selection_row_focus_id(SelectionRow::Worktree(project_id(1), worktree)),
        selection_row_focus_id(SelectionRow::Worktree(project_id(2), worktree)),
    );
}

#[cfg(unix)]
#[test]
fn changed_files_whose_names_read_alike_keep_their_own_controls() {
    let key = |bytes: &[u8]| {
        source_control_model::path_key(&crate::repository::RepoPath::from_bytes(bytes).unwrap())
    };
    assert_ne!(key(b"caf\xe8.txt"), key(b"caf\xe9.txt"));
    assert_eq!(key("café.txt".as_bytes()), "café.txt");
}

#[test]
fn ranked_search_prefers_prefixes_then_substrings_then_abbreviations_and_paths() {
    let mut entry = project();
    entry.worktrees = vec![
        worktree(20, "x-fix-y", false),
        worktree(21, "fancy-index", false),
        worktree(22, "fix", false),
    ]
    .into();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    state.nav.query = "fix".into();
    let filtered = filtered_projects(&model, &state, false);
    assert_eq!(
        filtered[0]
            .worktrees
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [22, 20, 21].map(|id| WorktreeId::from_uuid(Uuid::from_u128(id)))
    );
    assert!(search_score("fix", "fix") < search_score("prefix-fix", "fix"));
    assert!(search_score("prefix-fix", "fix") < search_score("fancy-index", "fix"));
    assert!(
        model.projects[0].worktrees[0]
            .search_rank("/repo/")
            .unwrap()
            >= 10_000
    );
}

#[test]
fn renaming_a_project_refreshes_search_and_accessible_labels() {
    let mut project = project();
    project.set_name("git-metadata".into());
    assert!(project.matches("git-metadata"));
    let open_id = project.chrome.open_id.clone();

    project.set_name("Primary Checkout".into());

    assert_eq!(project.name, "Primary Checkout");
    assert!(project.matches("primary checkout"));
    assert!(!project.matches("git-metadata"));
    assert_eq!(&*project.chrome.heading_name, "Project Primary Checkout");
    assert_eq!(project.chrome.open_id, open_id);
}

#[test]
fn fuzzy_highlights_preserve_utf8_boundaries_and_casefold_expansions() {
    assert_eq!(
        search_highlight_ranges("Feature authentication", "fauth"),
        Vec::<std::ops::Range<usize>>::new()
    );
    assert_eq!(search_highlight_ranges("Straße", "ss"), vec![4..6]);
    assert_eq!(search_highlight_ranges("Éclair", "écl"), vec![0..4]);
    assert!(search_highlight_ranges("Feature", "missing").is_empty());
    assert!(search_highlight_ranges("Feature", "").is_empty());
}

#[test]
fn search_navigation_and_escape_require_enabled_input_focus() {
    use cosmic::iced::{
        Event, Rectangle,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    for key in [
        keyboard::key::Named::ArrowDown,
        keyboard::key::Named::Escape,
    ] {
        for (focused, modal) in [(false, false), (true, false), (true, true)] {
            let state = SidebarState::default();
            let renderer = headless_renderer();
            let mut element = search(&state, modal);
            let mut tree = Tree::new(&element);
            let viewport = Rectangle::with_size(Size::new(240.0, 48.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            if focused {
                element.as_widget_mut().operate(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &mut operation::focusable::focus::<()>(search_focus_id()),
                );
            }
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key),
                    modified_key: keyboard::Key::Named(key),
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ArrowDown),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert_eq!(
                messages,
                if focused && !modal {
                    vec![if key == keyboard::key::Named::Escape {
                        SidebarAction::ToggleControls
                    } else {
                        SidebarAction::FocusFirstSearchResult
                    }]
                } else {
                    vec![]
                }
            );
        }
    }
}

#[test]
fn waiting_indicator_survives_read_acknowledgement_and_ci_does_not_recolor_pr_state() {
    assert!(
        attention_indicator::<SidebarAction>(AttentionSummary::card(
            Some(crate::agent::ActivityState::Waiting),
            false,
            None
        ))
        .is_some()
    );
    assert!(
        attention_indicator::<SidebarAction>(AttentionSummary::card(None, true, None)).is_some()
    );
    assert!(
        attention_indicator::<SidebarAction>(AttentionSummary::card(None, false, None)).is_none()
    );
    let mut pr = project().pull_requests[0].clone();
    pr.needs_review = false;
    pr.draft = false;
    pr.state = Some(WorktreePullRequestState::Open);
    for checks in [
        CheckStatus::Failing,
        CheckStatus::Pending,
        CheckStatus::Passing,
    ] {
        pr.checks = checks;
        assert_eq!(pull_request_tone(&pr), PullRequestTone::Neutral);
    }
    pr.state = Some(WorktreePullRequestState::Closed);
    assert_eq!(pull_request_tone(&pr), PullRequestTone::Danger);
}

fn worktree(id: u128, branch: &str, dirty: bool) -> SidebarWorktree {
    let mut row = SidebarWorktree::from_repository(
        &WorktreeRecord {
            id: WorktreeId::from_uuid(Uuid::from_u128(id)),
            path: PathBuf::from(format!("/repo/{branch}")),
            created_at_unix_ms: None,
            head_oid: None,
            branch: Some(format!("refs/heads/{branch}")),
            detached: false,
            bare: false,
            lock: WorktreeLock::default(),
            prunable_reason: None,
        },
        Some(&StatusSnapshot {
            untracked_omitted: false,
            untracked_overflow: false,
            head: crate::repository::HeadState::Unknown,
            tracking: TrackingState::NoUpstream,
            dirty: DirtyState {
                unstaged: if dirty { 1 } else { 0 },
                ..DirtyState::default()
            },
            // `dirty` counts what `entries` lists, so a fixture that
            // claimed a modified file without naming one would describe a
            // snapshot the parser cannot produce.
            entries: if dirty {
                vec![ChangedPath {
                    path: RepoPath::parse("src/lib.rs").unwrap(),
                    old_path: None,
                    area: ChangeArea::Unstaged,
                    kind: ChangeKind::Modified,
                    conflict: None,
                    submodule: false,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    link: Some(false),
                }]
            } else {
                Vec::new()
            },
        }),
    );
    row.head_repository =
        Some(crate::github::GitHubRepoKey::new("github.com", None, "example", "cagents").unwrap());
    row
}

fn project() -> SidebarProject {
    let mut project = SidebarProject::new(
        project_id(1),
        RepositoryId(Uuid::from_u128(10)),
        "Cagents".into(),
        "/repo/cagents".into(),
        vec![worktree(2, "main", false), worktree(3, "fix-sidebar", true)],
        vec![SidebarPullRequest::new(
            project_id(1),
            42,
            "Polish sidebar".into(),
            Url::parse("https://github.com/example/cagents/pull/42").unwrap(),
            "fix-sidebar".into(),
            Some("octocat".into()),
            false,
            CheckStatus::Failing,
        )],
    );
    project.pull_requests[0].head_repository = project.worktrees[0].head_repository.clone();
    let pr = project.pull_requests[0].clone();
    project.worktrees[1].set_pull_request(pr);
    project
}

/// Existing row interaction contracts exercise the Expanded presentation,
/// with the Attention list's Working section open.
fn expanded_worktree_state() -> SidebarState {
    let mut state = SidebarState::default();
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
    state.unfold_in_progress();
    state
}

fn display_project() -> SidebarProject {
    let mut entry = project();
    entry.worktrees[0].path = entry.repository.clone();
    entry.channels = vec![
        SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(91)),
            "Planning".into(),
            false,
            None,
            false,
            0,
            false,
            1,
        ),
        SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(92)),
            "Review".into(),
            false,
            None,
            false,
            0,
            false,
            2,
        ),
    ];
    entry
}

#[test]
fn worktree_display_resolves_sparse_overrides_and_default_reset() {
    use crate::settings::SidebarWorktrees::*;
    let mut state = SidebarState::default();
    let project = project_id(1);
    assert_eq!(state.worktree_display(project), Grouped);
    state.set_sidebar_worktrees(Hidden);
    assert_eq!(state.worktree_display(project), Hidden);
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project,
        mode: Some(Expanded),
    });
    state.set_sidebar_worktrees(Grouped);
    assert_eq!(state.worktree_display(project), Expanded);
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project,
        mode: None,
    });
    assert_eq!(state.worktree_display(project), Grouped);
    assert!(state.nav.worktree_display_overrides.is_empty());
}

#[test]
fn show_checkouts_clears_a_projects_hidden_mode_or_shows_them_everywhere() {
    use crate::settings::SidebarWorktrees::*;
    use widget::menu::Action as _;
    let project = project_id(1);
    for global in [Grouped, Expanded, Hidden] {
        let mut state = SidebarState::default();
        state.set_sidebar_worktrees(global);
        state.apply(&SidebarAction::SetWorktreeDisplay {
            project_id: project,
            mode: Some(Hidden),
        });
        let message = ContextCommand::ShowCheckouts(project, global).message();
        state.apply(&message);
        if global == Hidden {
            // A hidden default hides them everywhere, so only showing
            // them everywhere shows this project's; its own mode stays.
            assert_eq!(message, SidebarAction::ToggleCheckouts);
            assert_eq!(
                state.nav.worktree_display_overrides.get(&project),
                Some(&Hidden)
            );
        } else {
            assert_eq!(state.worktree_display(project), global);
            assert!(state.nav.worktree_display_overrides.is_empty());
        }
    }
}

#[test]
fn worktree_display_persistence_round_trip_and_legacy_default() {
    use crate::settings::SidebarWorktrees::*;
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project_id(1),
        mode: Some(Hidden),
    });
    state.apply(&SidebarAction::ToggleWorktrees(project_id(2)));
    let bytes = serde_json::to_vec(&state.saved_view()).unwrap();
    let mut restored = SidebarState::default();
    restored.restore_view(serde_json::from_slice(&bytes).unwrap());
    let settings = crate::settings::AppSettings {
        sidebar_worktree_overrides: state.nav.worktree_display_overrides.clone(),
        ..crate::settings::AppSettings::default()
    };
    let settings: crate::settings::AppSettings =
        toml::from_str(&toml::to_string(&settings).unwrap()).unwrap();
    restored.set_worktree_overrides(settings.sidebar_worktree_overrides);
    assert_eq!(restored.worktree_display(project_id(1)), Hidden);
    assert_eq!(restored.worktree_display(project_id(2)), Grouped);
    assert!(
        restored
            .nav
            .expanded_worktree_groups
            .contains(&project_id(2))
    );
    let mut legacy = serde_json::to_value(state.saved_view()).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("worktree_display_overrides");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("expanded_worktree_groups");
    restored.restore_view(serde_json::from_value(legacy).unwrap());
    assert_eq!(
        restored.worktree_display(project_id(1)),
        Hidden,
        "restoring a view cannot overwrite preferences"
    );
    assert!(restored.nav.expanded_worktree_groups.is_empty());
}

#[test]
fn worktree_display_order_preserves_channels_primary_and_saved_expanded_order() {
    use crate::settings::SidebarWorktrees::*;
    use crate::workspace_model::NavigationItem;
    let mut entry = display_project();
    let id = entry.id;
    let primary = SelectionRow::Worktree(id, entry.worktrees[0].id);
    let extra = SelectionRow::Worktree(id, entry.worktrees[1].id);
    let first = SelectionRow::Channel(entry.channels[0].id);
    let second = SelectionRow::Channel(entry.channels[1].id);
    entry.navigation_order = vec![
        NavigationItem::Worktree(entry.worktrees[1].path.clone()),
        NavigationItem::Channel(entry.channels[0].id),
        NavigationItem::Worktree(entry.worktrees[0].path.clone()),
        NavigationItem::Channel(entry.channels[1].id),
    ];
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(id), first, primary, second]
    );
    state.apply(&SidebarAction::ToggleWorktrees(id));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(id), first, primary, second, extra]
    );
    state.set_sidebar_worktrees(Expanded);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(id), extra, first, primary, second]
    );
    state.set_sidebar_worktrees(Hidden);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(id), first, second],
        "hidden checkouts include the root"
    );
    assert_eq!(
        workspace_cycle(&model, &state).len(),
        4,
        "hidden worktrees remain keyboard destinations"
    );
}

/// "Next decision" goes down the list as it is drawn, with each pane outside
/// a channel at its own row or its checkout's, however checkouts are shown.
#[test]
fn rows_in_sidebar_order_match_the_list_as_drawn() {
    use crate::settings::SidebarWorktrees;
    use crate::workspace_model::NavigationItem;
    let mut entry = display_project();
    entry.kind = ProjectKind::Git;
    let id = entry.id;
    entry.panes = entry
        .worktrees
        .iter()
        .rev()
        .map(|worktree| {
            SidebarCard::new(
                CardId::new(),
                "Pane".into(),
                false,
                Some(worktree.id),
                AttentionSummary::default(),
            )
        })
        .collect();
    let moved = vec![
        NavigationItem::Worktree(entry.worktrees[1].path.clone()),
        NavigationItem::Channel(entry.channels[0].id),
        NavigationItem::Worktree(entry.worktrees[0].path.clone()),
        NavigationItem::Channel(entry.channels[1].id),
    ];
    for order in [Vec::new(), moved] {
        entry.navigation_order = order;
        for display in SidebarWorktrees::ALL {
            let mut state = SidebarState::default();
            state.set_sidebar_worktrees(display);
            if display == SidebarWorktrees::Grouped {
                state.apply(&SidebarAction::ToggleWorktrees(id));
            }
            let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
            let drawn: Vec<_> = visible_selection_rows(&model, &state, false)
                .into_iter()
                .filter_map(|row| match row {
                    SelectionRow::Worktree(_, worktree) => entry
                        .panes
                        .iter()
                        .find(|pane| pane.worktree == Some(worktree))
                        .map(|pane| SelectionRow::Card(pane.id)),
                    SelectionRow::Project(_) => None,
                    row => Some(row),
                })
                .collect();
            assert_eq!(rows_in_sidebar_order(&entry, &state), drawn, "{display:?}");
        }
    }
}

#[test]
fn worktree_display_rolls_up_strongest_attention_without_opening_group() {
    use crate::agent::ActivityState;
    let renderer = headless_renderer();
    let entry = display_project();
    let id = entry.id;
    let worktree = entry.worktrees[1].id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    state.observe_agent_update(CardId::new(), id, worktree);
    assert_eq!(
        state.nav.grouped_attention(&model.projects[0]).state(),
        Some(AttentionState::Unread)
    );
    state.set_agent_activity(
        CardId::new(),
        id,
        worktree,
        crate::agent::Activity::new(crate::agent::Provider::Claude, ActivityState::Working),
    );
    state.set_agent_activity(
        CardId::new(),
        id,
        worktree,
        crate::agent::Activity::new(crate::agent::Provider::Claude, ActivityState::Waiting),
    );
    assert_eq!(
        state.nav.grouped_attention(&model.projects[0]).state(),
        Some(AttentionState::Waiting)
    );
    assert!(!state.nav.worktree_group_expanded(&model.projects[0]));
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    assert!(
        names.iter().any(
            |name| name.starts_with("Worktrees (1)") && name.contains("waiting for your input")
        )
    );
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Hidden);
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    assert!(names.iter().any(|name| name.starts_with("Project Cagents")
        && name.contains("1 agent waiting for your input")));
}

#[test]
fn worktree_display_keeps_operations_and_a_selected_checkout_visible_unless_hidden() {
    use crate::settings::SidebarWorktrees::*;
    let renderer = headless_renderer();
    let mut entry = display_project();
    let id = entry.id;
    let worktree = entry.worktrees[1].id;
    let path = entry.worktrees[1].path.clone();
    entry.operations.push(WorktreeOperationRow {
        id: crate::model::OperationId::new(),
        label: "Creating topic".into(),
        detail: "Creating topic worktree".into(),
        phase: WorktreeOperationPhase::Working,
        cancellable: true,
        reopenable: false,
    });
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    for mode in [Grouped, Expanded, Hidden] {
        let mut state = SidebarState::default();
        state.set_sidebar_worktrees(mode);
        state.apply(&SidebarAction::ToggleProject(id));
        let names = accessible_names(&renderer, project_list(&model, &state, false, false));
        assert!(
            names.iter().any(|name| name.contains("Creating topic")),
            "{mode:?}"
        );
        state.apply(&SidebarAction::ToggleProject(id));
        state.reveal_worktree(&model.projects[0], worktree, true);
        state.apply(&SidebarAction::OpenWorktree {
            project_id: id,
            worktree_id: worktree,
            path: path.clone(),
        });
        assert_eq!(
            visible_selection_rows(&model, &state, false)
                .contains(&SelectionRow::Worktree(id, worktree)),
            mode != Hidden,
            "{mode:?}: a hidden checkout stays hidden when selected"
        );
        if mode == Grouped {
            assert!(state.nav.worktree_group_expanded(&model.projects[0]));
        }
        model.projects[0].channels[0].selected = true;
        state.set_channel_selected(true);
        if mode == Hidden {
            assert!(
                !visible_selection_rows(&model, &state, false)
                    .contains(&SelectionRow::Worktree(id, worktree))
            );
        }
        model.projects[0].channels[0].selected = false;
        state.set_channel_selected(false);
    }
}

/// What a list publishes, in tree order: its focusable ids and its texts.
#[derive(Default)]
struct Published {
    focusable: Vec<Id>,
    texts: Vec<String>,
}

impl cosmic::iced::advanced::widget::Operation for Published {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _: Rectangle,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
    ) {
        self.focusable.extend(id.cloned());
    }
    fn text(&mut self, _: Option<&Id>, _: Rectangle, text: &str) {
        self.texts.push(text.to_owned());
    }
}

fn published(element: &mut Element<'_, SidebarAction>) -> Published {
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(320.0, 4_000.0)),
    );
    let mut published = Published::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut published);
    published
}

/// The rows the list draws, in the order it draws them: every row the
/// model could give, found by the focusable control that opens it.
fn drawn_rows(model: &SidebarModel, state: &SidebarState, compact: bool) -> Vec<SelectionRow> {
    let rows: std::collections::HashMap<Id, SelectionRow> = model
        .projects
        .iter()
        .flat_map(|project| {
            std::iter::once(SelectionRow::Project(project.id))
                .chain(
                    project
                        .channels
                        .iter()
                        .map(|channel| SelectionRow::Channel(channel.id)),
                )
                .chain(
                    project
                        .worktrees
                        .iter()
                        .map(|worktree| SelectionRow::Worktree(project.id, worktree.id)),
                )
                .chain(project.panes.iter().map(|card| SelectionRow::Card(card.id)))
        })
        .chain(
            model
                .other_folders
                .iter()
                .map(|card| SelectionRow::Card(card.id)),
        )
        .map(|row| (selection_row_focus_id(row), row))
        .collect();
    published(&mut project_list(model, state, compact, false))
        .focusable
        .into_iter()
        .filter_map(|id| rows.get(&id).copied())
        .collect()
}

/// A project with checkouts hidden: a pane idle in its root checkout,
/// and in its linked worktree one with unread news and one working.
/// The root's pane comes second in workspace order.
fn hidden_checkouts_scene() -> (SidebarModel, SidebarState, [CardId; 3]) {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let project = model.projects[0].id;
    let root = &model.projects[0].worktrees[0];
    let linked = &model.projects[0].worktrees[1];
    assert!(model.projects[0].is_primary_worktree(&root.path));
    let pane = |id: u128, title: &str| {
        let mut card = compact_attention_terminal(CardId::from_uuid(Uuid::from_u128(id)));
        card.title = title.into();
        card
    };
    let unread = pane(71, "Review agent");
    let idle = pane(72, "Shell");
    let working = pane(73, "Build");
    let ids = [idle.id, unread.id, working.id];
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: [
            (unread.id, linked.path.clone()),
            (idle.id, root.path.clone()),
            (working.id, linked.path.clone()),
        ]
        .into_iter()
        .collect(),
        cards: vec![unread, idle, working].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Hidden);
    state.observe_agent_update(ids[1], project, linked.id);
    state.set_agent_activity(
        ids[2],
        project,
        linked.id,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    (model, state, ids)
}

#[test]
fn hidden_checkouts_give_every_open_pane_a_row_in_their_place() {
    let (model, mut state, [idle, unread, working]) = hidden_checkouts_scene();
    let entry = &model.projects[0];
    let project = entry.id;
    let root = entry.worktrees[0].label().to_owned();
    let linked = entry.worktrees[1].label().to_owned();
    let channels = [
        SelectionRow::Channel(entry.channels[1].id),
        SelectionRow::Channel(entry.channels[0].id),
    ];
    let panes = [
        SelectionRow::Card(idle),
        SelectionRow::Card(unread),
        SelectionRow::Card(working),
    ];
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(
        rows,
        [&[SelectionRow::Project(project)][..], &channels, &panes].concat(),
        "no checkout row, the root's included; panes follow the checkout order"
    );
    assert_eq!(
        drawn_rows(&model, &state, false),
        rows,
        "keyboard order is drawn order"
    );

    let list = published(&mut project_list(&model, &state, false, false));
    assert!(
        list.texts.contains(&format!(" · {root}")),
        "{:?}",
        list.texts
    );
    assert!(
        list.texts.contains(&format!(" · {linked}")),
        "{:?}",
        list.texts
    );
    let renderer = headless_renderer();
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    assert!(
        names.contains(&format!("Open pane Shell in {root}")),
        "{names:?}"
    );
    for (title, news) in [("Review agent", "unread"), ("Build", "working")] {
        let prefix = format!("Open pane {title} in {linked}, ");
        assert!(
            names
                .iter()
                .any(|name| name.starts_with(&prefix) && name.to_lowercase().contains(news)),
            "{title} names its {news} state: {names:?}"
        );
    }

    // The rail draws every pane too, and keyboard order agrees with it.
    let rail = visible_selection_rows(&model, &state, true);
    assert_eq!(drawn_rows(&model, &state, true), rail);
    assert!(panes.iter().all(|pane| rail.contains(pane)), "{rail:?}");
    assert!(
        !rail
            .iter()
            .any(|row| matches!(row, SelectionRow::Worktree(..))),
        "{rail:?}"
    );

    // A project with nothing open keeps its row.
    let mut empty = model.clone();
    empty.projects[0].panes.clear();
    empty.projects[0].channels.clear();
    assert_eq!(
        visible_selection_rows(&empty, &state, false),
        vec![SelectionRow::Project(project)]
    );

    // The Attention list has only what is at work, under Working: neither
    // the idle pane nor the one with news needs the user.
    state.unfold_in_progress();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Card(working)]
    );
    assert_eq!(
        in_progress_rows(&model, &state, false)
            .into_iter()
            .map(InProgressRow::row)
            .collect::<Vec<_>>(),
        vec![SelectionRow::Card(working)]
    );
}

#[test]
fn hiding_checkouts_by_default_overrides_every_projects_own_mode() {
    use crate::settings::SidebarWorktrees::*;
    let (model, mut state, [idle, unread, working]) = hidden_checkouts_scene();
    let entry = &model.projects[0];
    let project = entry.id;
    let checkouts = [
        SelectionRow::Worktree(project, entry.worktrees[0].id),
        SelectionRow::Worktree(project, entry.worktrees[1].id),
    ];
    let panes = [idle, unread, working].map(SelectionRow::Card);
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project,
        mode: Some(Expanded),
    });
    let hidden = sidebar_props(&model, &state);
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(state.worktree_display(project), Hidden);
    assert!(checkouts.iter().all(|row| !rows.contains(row)), "{rows:?}");
    assert!(panes.iter().all(|row| rows.contains(row)), "{rows:?}");
    assert_eq!(
        state.nav.worktree_display_overrides.get(&project),
        Some(&Expanded),
        "the project's own mode is kept"
    );

    // Shown again, the project's own mode applies as before.
    state.set_sidebar_worktrees(Grouped);
    assert_ne!(hidden, sidebar_props(&model, &state), "the list redraws");
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(state.worktree_display(project), Expanded);
    assert!(checkouts.iter().all(|row| rows.contains(row)), "{rows:?}");
    assert!(panes.iter().all(|row| !rows.contains(row)), "{rows:?}");

    // A project hiding its own checkouts lists its panes the same way.
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project,
        mode: Some(Hidden),
    });
    let rows = visible_selection_rows(&model, &state, false);
    assert!(checkouts.iter().all(|row| !rows.contains(row)), "{rows:?}");
    assert!(panes.iter().all(|row| rows.contains(row)), "{rows:?}");
    assert_eq!(drawn_rows(&model, &state, false), rows);
}

/// While their experiment is off, the sidebar withholds checkouts: every
/// project lists its panes whatever modes the settings hold, nothing offers
/// to show them, and those modes apply again once checkouts are offered.
#[test]
fn withheld_checkouts_list_panes_and_offer_no_way_to_show_them() {
    use crate::settings::SidebarWorktrees::*;
    let (model, mut state, [idle, unread, working]) = hidden_checkouts_scene();
    let entry = &model.projects[0];
    let project = entry.id;
    let checkouts = [
        SelectionRow::Worktree(project, entry.worktrees[0].id),
        SelectionRow::Worktree(project, entry.worktrees[1].id),
    ];
    let panes = [idle, unread, working].map(SelectionRow::Card);
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let offers_toggle = |state: &SidebarState| {
        published(&mut header(&model, state, false, false, false, &shortcuts))
            .focusable
            .contains(&checkouts_toggle_focus_id())
    };
    // As saved by someone who showed them before they were withheld.
    state.set_sidebar_worktrees(Grouped);
    state.apply(&SidebarAction::SetWorktreeDisplay {
        project_id: project,
        mode: Some(Expanded),
    });
    let offered = sidebar_props(&model, &state);

    state.withhold_checkouts(true);
    assert_ne!(offered, sidebar_props(&model, &state), "the list redraws");
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(state.worktree_display(project), Hidden);
    assert!(checkouts.iter().all(|row| !rows.contains(row)), "{rows:?}");
    assert!(panes.iter().all(|row| rows.contains(row)), "{rows:?}");
    assert_eq!(drawn_rows(&model, &state, false), rows);
    assert!(!offers_toggle(&state), "the header has no checkouts toggle");
    assert!(
        published(&mut header(&model, &state, false, false, false, &shortcuts))
            .focusable
            .contains(&attention_filter_focus_id()),
        "the rest of the header stays"
    );
    assert_eq!(
        state.checkout_choices(project),
        None,
        "the project menu offers no checkout choices"
    );

    state.withhold_checkouts(false);
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(state.worktree_display(project), Expanded);
    assert!(checkouts.iter().all(|row| rows.contains(row)), "{rows:?}");
    assert!(offers_toggle(&state));
    assert_eq!(
        state.checkout_choices(project),
        Some((Grouped, Some(Expanded)))
    );
}

#[test]
fn a_hidden_checkout_stays_hidden_when_current_and_its_pane_or_project_says_so() {
    let (model, mut state, [_, unread, _]) = hidden_checkouts_scene();
    let entry = &model.projects[0];
    let project = entry.id;
    let linked = &entry.worktrees[1];
    state.apply(&SidebarAction::OpenWorktree {
        project_id: project,
        worktree_id: linked.id,
        path: linked.path.clone(),
    });
    assert!(
        !visible_selection_rows(&model, &state, false)
            .contains(&SelectionRow::Worktree(project, linked.id))
    );
    // With no pane of it current, the project row marks the place.
    assert_eq!(
        header_selection(entry, &state, state.drawn_selection()),
        Some(SidebarSelection::Project(project))
    );
    // Among the bots, one of their rows does.
    state.set_among_bots(true);
    assert_eq!(state.drawn_selection(), None);
    state.set_among_bots(false);
    state.follow_card(Some(unread));
    assert!(
        entry
            .panes
            .iter()
            .any(|card| card.id == unread && state.follows_card(card))
    );
    assert_eq!(
        header_selection(entry, &state, state.drawn_selection()),
        None,
        "the current pane's row marks it instead"
    );
}

#[test]
fn search_finds_pane_rows_by_title_or_checkout() {
    let (model, mut state, [idle, unread, working]) = hidden_checkouts_scene();
    let project = model.projects[0].id;
    let linked = model.projects[0].worktrees[1].label().to_owned();
    state.apply(&SidebarAction::SearchChanged(linked));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(project),
            SelectionRow::Card(unread),
            SelectionRow::Card(working),
        ]
    );
    state.apply(&SidebarAction::SearchChanged("shell".into()));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(project), SelectionRow::Card(idle)]
    );
}

#[test]
fn hidden_checkouts_leave_folders_and_unowned_news_alone() {
    let (mut model, mut state, [idle, unread, _]) = hidden_checkouts_scene();

    // The unread news shows once: on its pane's row, or on the header
    // while a search leaves that row out. Each row's name says its count,
    // and no badge's digits are read beside it. The working badge beside
    // Build says none.
    let renderer = headless_renderer();
    let unread_badges = |state: &SidebarState| {
        let names = accessible_names(&renderer, project_list(&model, state, false, false));
        assert!(!names.iter().any(|name| name == "1"), "{names:?}");
        let badges = names
            .iter()
            .filter(|name| name.starts_with("Open ") || name.starts_with("Project "))
            .filter(|name| name.ends_with(", 1 unread chat"))
            .count();
        (badges, names)
    };
    let (badges, names) = unread_badges(&state);
    assert_eq!(badges, 1, "{names:?}");
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Open pane Review agent"))
    );
    state.apply(&SidebarAction::SearchChanged("build".into()));
    let (badges, names) = unread_badges(&state);
    assert_eq!(badges, 1, "{names:?}");
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Open pane Review agent"))
    );
    state.apply(&SidebarAction::SearchChanged(String::new()));

    // A folder has no checkouts to hide, so it lists no pane rows.
    model.projects[0].kind = ProjectKind::Folder;
    assert!(!state.lists_panes(&model.projects[0]));
    let rows = visible_selection_rows(&model, &state, false);
    assert!(
        ![idle, unread]
            .iter()
            .any(|card| rows.contains(&SelectionRow::Card(*card))),
        "{rows:?}"
    );
}

/// The rail's project chip leaves news to the pane rows drawn under it,
/// and still carries what none of them does, as the expanded header
/// does: a search that leaves out the unread pane's row must not take
/// its news off the rail while checkouts are hidden.
#[test]
fn hidden_checkouts_keep_news_no_drawn_row_carries_on_the_rail_chip() {
    let (model, mut state, _) = hidden_checkouts_scene();
    let renderer = headless_renderer();
    let unread_badges = |state: &SidebarState| {
        let badges = rail_unread_dots(project_list(&model, state, true, false));
        let names = accessible_names(&renderer, project_list(&model, state, true, false));
        (badges, names)
    };
    let (badges, names) = unread_badges(&state);
    assert_eq!(badges, 1, "on the pane's row alone: {names:?}");
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Open pane Review agent"))
    );

    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("build".into()));
    let (badges, names) = unread_badges(&state);
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Open pane Review agent")),
        "the search leaves the unread pane out: {names:?}"
    );
    assert!(
        names.iter().any(|name| name.starts_with("Open pane Build")),
        "the chip has a drawn row under it: {names:?}"
    );
    assert_eq!(badges, 1, "the chip carries the news: {names:?}");
}

#[test]
fn a_quiet_alias_cannot_file_unowned_news_under_its_project() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let linked = model.projects[0].worktrees[1].path.clone();
    let canonical = compact_attention_terminal(CardId::new());
    let mut alias = canonical.clone();
    alias.id = CardId::new();
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: [(alias.id, linked)].into_iter().collect(),
        cards: vec![canonical.clone(), alias.clone()].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Hidden);
    state.observe_card_update(canonical.id);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(model.projects[0].panes.is_empty());
    // The news still has one row, which either pane leads to.
    let [row] = model.other_folders.as_slice() else {
        panic!("one row for the conversation");
    };
    assert_eq!((row.id, row.attention.unread), (canonical.id, 1));
    assert_eq!(state.attention_card_row(alias.id), Some(canonical.id));
}

/// An agent whose folder no listed project holds still waits for the person,
/// so its pane has a row like any other, after the projects.
#[test]
fn panes_outside_every_project_are_listed_after_the_projects() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let [waiting, working, quiet] =
        [101, 102, 103].map(|id| CardId::from_uuid(Uuid::from_u128(id)));
    let durable = pane_workspace(&[
        (waiting, Path::new("/srv/one/notes")),
        (working, Path::new("/srv/two/notes")),
        (quiet, Path::new("/repo/cagents/.worktrees/deleted")),
    ]);
    let mut state = expanded_worktree_state();
    for (card, activity) in [
        (waiting, ActivityState::Waiting),
        (working, ActivityState::Working),
    ] {
        state.set_card_activity(card, Activity::new(Provider::Codex, activity));
    }
    refresh_attention(&mut state, &mut model, &durable);

    assert!(model.projects[0].panes.is_empty());
    assert_eq!(
        model
            .other_folders
            .iter()
            .map(|card| (card.id, card.place(None)))
            .collect::<Vec<_>>(),
        [
            (waiting, Some("one/notes")),
            (working, Some("two/notes")),
            (quiet, Some("deleted")),
        ],
        "folders of one name are told apart"
    );
    let rows = [waiting, working, quiet].map(SelectionRow::Card);
    let listed = visible_selection_rows(&model, &state, false);
    assert_eq!(listed.first(), Some(&SelectionRow::Project(project_id(1))));
    assert!(listed.ends_with(&rows), "{listed:?}");
    assert!(drawn_rows(&model, &state, false).ends_with(&rows));
    for row in rows {
        assert_eq!(
            pane_row_place(&model, &state, false, row),
            Some(PaneRowPlace::OtherFolders)
        );
        let current = navigation::Current::find(&model, row).expect("the row opens");
        assert!(current.project().is_none());
    }
    state.follow_card(Some(working));
    assert_eq!(state.drawn_followed_card(), Some(working));

    state.apply(&SidebarAction::SearchChanged("srv/two".into()));
    assert_eq!(visible_selection_rows(&model, &state, false), [rows[1]]);
    state.apply(&SidebarAction::SearchChanged(String::new()));

    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [rows[0], rows[1]],
        "the waiting pane, then the one under Working"
    );
    assert_eq!(
        pane_row_place(&model, &state, false, rows[1]),
        Some(PaneRowPlace::InProgress)
    );
    assert_eq!(
        in_progress_rows(&model, &state, false)[0].place(),
        "two/notes"
    );
}

/// A pane whose checkout two projects list is in neither, and goes back under
/// its project once only one does. The heading goes with the last such pane.
#[test]
fn a_pane_two_projects_claim_is_listed_apart_until_one_does() {
    let entry = project();
    let mut other = entry.clone();
    other.id = project_id(99);
    let card = CardId::from_uuid(Uuid::from_u128(104));
    let durable = pane_workspace(&[(card, &entry.worktrees[1].path)]);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry, other]);
    let mut state = expanded_worktree_state();
    let headed = |model: &SidebarModel, state: &SidebarState| {
        laid_out_texts(
            project_list(model, state, false, false),
            Size::new(320.0, 2_000.0),
        )
        .iter()
        .any(|(text, _)| text == OTHER_FOLDERS)
    };
    let ids = |rows: &[SidebarCard]| rows.iter().map(|card| card.id).collect::<Vec<_>>();
    refresh_attention(&mut state, &mut model, &durable);
    assert!(
        model
            .projects
            .iter()
            .all(|project| project.panes.is_empty())
    );
    assert_eq!(ids(&model.other_folders), [card]);
    assert!(headed(&model, &state));

    model.projects.pop();
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(ids(&model.projects[0].panes), [card]);
    assert!(model.other_folders.is_empty());
    assert!(!headed(&model, &state));
}

/// Panes outside every project say nothing of opening a first one: while it
/// loads, a device has yet to answer, or it failed, the list says so above
/// them.
#[test]
fn a_first_project_shows_its_progress_above_other_folders() {
    let card = CardId::from_uuid(Uuid::from_u128(105));
    let durable = pane_workspace(&[(card, Path::new("/srv/notes"))]);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    let mut state = SidebarState::default();
    refresh_attention(&mut state, &mut model, &durable);
    for (data_state, awaiting_device, button) in [
        (SidebarDataState::Ready, false, Some("Open folder")),
        (SidebarDataState::Ready, true, None),
        (SidebarDataState::Loading, false, None),
        (
            SidebarDataState::Error("No folder".into()),
            false,
            Some("Choose a folder"),
        ),
    ] {
        model.data_state = data_state;
        model.awaiting_device = awaiting_device;
        let names = accessible_names(
            &headless_renderer(),
            view(&model, &state, SidebarMode::Expanded, 320.0, false),
        );
        assert!(
            names.iter().any(|name| name.starts_with("Open pane Agent")),
            "{names:?}"
        );
        for label in ["Open folder", "Choose a folder"] {
            assert_eq!(
                names.iter().any(|name| name == label),
                button == Some(label),
                "{:?}: {names:?}",
                model.data_state
            );
        }
        assert_eq!(
            draws_work_spinner(&project_list(&model, &state, false, false)),
            button.is_none(),
            "{:?}",
            model.data_state
        );
    }
}

/// A search or a filter that finds nothing keeps its own way back, however
/// opening a first project went.
#[test]
fn a_first_projects_state_leaves_a_search_and_a_filter_their_way_back() {
    let card = CardId::from_uuid(Uuid::from_u128(107));
    let durable = pane_workspace(&[(card, Path::new("/srv/notes"))]);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    let mut searched = SidebarState::default();
    refresh_attention(&mut searched, &mut model, &durable);
    let mut filtered = searched.clone();
    searched.apply(&SidebarAction::SearchChanged("nothing".into()));
    filtered.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for data_state in [
        SidebarDataState::Loading,
        SidebarDataState::Error("No folder".into()),
    ] {
        model.data_state = data_state;
        for (state, way_back) in [(&searched, "Clear search"), (&filtered, "Show all")] {
            let names = accessible_names(
                &headless_renderer(),
                project_list(&model, state, false, false),
            );
            assert!(
                names.iter().any(|name| name.starts_with(way_back)),
                "{way_back}, {:?}: {names:?}",
                model.data_state
            );
            assert!(!names.iter().any(|name| name == "Choose a folder"));
            assert!(!draws_work_spinner(&project_list(
                &model, state, false, false
            )));
        }
    }
}

/// A sign-in or an install runs in the home folder, which is no work of the
/// person's there. It has a row only while it waits for them.
#[test]
fn a_sign_in_or_an_install_outside_every_project_has_a_row_only_while_it_waits() {
    use crate::agent::{Activity, ActivityState, Provider};
    let shell = crate::model::LaunchRecipe::shell("/srv/home".into()).unwrap();
    let mut sign_in = shell.clone();
    sign_in.program = "claude".into();
    sign_in.arguments = vec!["auth".into(), "login".into()];
    let install = crate::account::install::recipe(Provider::Codex, shell);
    for launch in [sign_in, install] {
        let mut card = compact_attention_terminal(CardId::new());
        let id = card.id;
        let crate::model::CardKind::Terminal(session) = &mut card.kind else {
            unreachable!("the fixture is a terminal");
        };
        session.launch = launch;
        let durable = Arc::new(crate::model::WorkspaceState {
            cards: vec![card].into(),
            ..Default::default()
        });
        let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
        let mut state = SidebarState::default();
        refresh_attention(&mut state, &mut model, &durable);
        assert!(model.other_folders.is_empty());

        state.set_card_activity(id, Activity::new(Provider::Claude, ActivityState::Waiting));
        refresh_attention(&mut state, &mut model, &durable);
        assert_eq!(model.other_folders.len(), 1);
        assert_eq!(model.other_folders[0].id, id);
    }
}

#[test]
fn the_checkouts_toggle_says_what_it_does_in_every_project() {
    use iced_accessibility::accesskit::Toggled;
    let renderer = headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let mut state = SidebarState::default();
    for compact in [false, true] {
        for (mode, pressed, tooltip) in [
            (
                crate::settings::SidebarWorktrees::Grouped,
                Toggled::True,
                "Hide worktrees",
            ),
            (
                crate::settings::SidebarWorktrees::Expanded,
                Toggled::True,
                "Hide worktrees",
            ),
            (
                crate::settings::SidebarWorktrees::Hidden,
                Toggled::False,
                "Show worktrees in every project",
            ),
        ] {
            state.set_sidebar_worktrees(mode);
            assert_eq!(checkouts_toggle_tooltip(&state), tooltip);
            let mut element = header(&model, &state, compact, false, false, &shortcuts);
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(1280.0, 4_000.0)),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                cosmic::iced::advanced::mouse::Cursor::Unavailable,
            );
            let buttons: Vec<_> = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .map(|node| node.node())
                .filter(|node| node.label().is_some())
                .collect();
            let bell = buttons
                .iter()
                .position(|node| node.label() == Some("Show projects needing attention"))
                .expect("the bell");
            assert_eq!(buttons[bell].toggled(), Some(Toggled::False));
            let toggle = buttons.get(bell + 1).expect("beside the bell");
            assert_eq!(
                (toggle.label(), toggle.toggled()),
                (Some("Show worktrees"), Some(pressed)),
                "{mode:?}, compact {compact}: the name stays and it is pressed while they show"
            );
            assert!(
                !buttons.iter().any(|node| node
                    .label()
                    .is_some_and(|name| name.to_lowercase().contains("main"))),
                "{mode:?}, compact {compact}"
            );
            let focusable = published(&mut header(
                &model, &state, compact, false, false, &shortcuts,
            ))
            .focusable;
            let toggle = focusable
                .iter()
                .position(|id| *id == checkouts_toggle_focus_id())
                .expect("the toggle takes keyboard focus");
            assert_eq!(
                focusable.get(toggle.wrapping_sub(1)),
                Some(&attention_filter_focus_id()),
                "it follows the bell"
            );
        }
    }
}

/// Only the All view lists checkouts. The setting persists, so the
/// toggle stays live in the Attention view and says which view it changes.
#[test]
fn the_checkouts_toggle_names_the_all_view_from_attention() {
    let mut state = SidebarState::default();
    state.nav.filter = SidebarFilter::Attention;
    for (mode, tooltip) in [
        (
            crate::settings::SidebarWorktrees::Grouped,
            "Hide worktrees in the All view",
        ),
        (
            crate::settings::SidebarWorktrees::Hidden,
            "Show worktrees in the All view",
        ),
    ] {
        state.set_sidebar_worktrees(mode);
        assert_eq!(checkouts_toggle_tooltip(&state), tooltip, "{mode:?}");
    }
}

#[test]
fn worktree_display_operations_survive_search_filters_and_unreachable_projects() {
    let renderer = headless_renderer();
    for phase in [
        WorktreeOperationPhase::Working,
        WorktreeOperationPhase::Failed,
    ] {
        for unreachable in [None, Some("Missing checkout".to_owned())] {
            let mut entry = display_project();
            entry.unreachable = unreachable;
            entry.operations.push(WorktreeOperationRow {
                id: crate::model::OperationId::new(),
                label: "Pending worktree".into(),
                detail: "Creating a worktree".into(),
                phase,
                cancellable: phase == WorktreeOperationPhase::Working,
                reopenable: false,
            });
            let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
            for mode in crate::settings::SidebarWorktrees::ALL {
                for filter in [SidebarFilter::All, SidebarFilter::Attention] {
                    let mut state = SidebarState::default();
                    state.set_sidebar_worktrees(mode);
                    state.apply(&SidebarAction::SetFilter(filter));
                    state.apply(&SidebarAction::SearchChanged("no matching project".into()));
                    for compact in [false, true] {
                        let names = accessible_names(
                            &renderer,
                            project_list(&model, &state, compact, false),
                        );
                        assert!(
                            names.iter().any(|name| name.contains("Pending worktree")),
                            "{mode:?} {filter:?} {phase:?} compact={compact}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn worktree_display_count_and_attention_fit_wide_and_narrow_rows() {
    use cosmic::iced::advanced::widget::Operation;
    struct Bounds {
        status_id: widget::Id,
        status: Option<Rectangle>,
        count: Option<Rectangle>,
    }
    impl Operation for Bounds {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, id: Option<&widget::Id>, bounds: Rectangle) {
            if id == Some(&self.status_id) {
                self.status = Some(bounds);
            }
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            if text == "126" {
                self.count = Some(bounds);
            }
        }
    }
    let renderer = headless_renderer();
    let mut project = display_project();
    for index in 0..125 {
        project
            .worktrees
            .push(worktree(index + 100, "topic", false));
    }
    let mut state = SidebarState::default();
    state.set_agent_activity(
        CardId::new(),
        project.id,
        project.worktrees[1].id,
        crate::agent::Activity::new(
            crate::agent::Provider::Claude,
            crate::agent::ActivityState::Waiting,
        ),
    );
    for width in [180.0, 260.0] {
        let mut row = worktree_group_row(&project, &state, false, false);
        let mut tree = Tree::new(&row);
        let node = row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 40.0)),
        );
        let mut bounds = Bounds {
            status_id: entity_id("worktrees.attention", project.id),
            status: None,
            count: None,
        };
        row.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut bounds);
        let status = bounds.status.unwrap();
        let count = bounds.count.unwrap();
        assert!(status.width >= f32::from(ROW_ICON_SIZE));
        assert!(
            count.x + count.width <= status.x,
            "count overlaps attention at {width}px: {count:?}, {status:?}"
        );
        assert!(status.x + status.width <= width);
    }
}

#[test]
fn worktree_display_disclosure_accepts_enter_and_space_and_modal_disables_both() {
    use cosmic::iced::{
        Event,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    let renderer = headless_renderer();
    let project = display_project();
    for modal in [false, true] {
        for key in [
            keyboard::Key::Named(keyboard::key::Named::Enter),
            keyboard::Key::Character(" ".into()),
        ] {
            let mut element = worktree_group_row(&project, &SidebarState::default(), false, modal);
            let mut tree = Tree::new(&element);
            let viewport = Rectangle::with_size(Size::new(260.0, 100.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::focusable::focus::<()>(worktree_group_focus_id(project.id)),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key,
                    physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text: None,
                    repeat: false,
                }),
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            assert_eq!(
                messages,
                if modal {
                    vec![]
                } else {
                    vec![SidebarAction::ToggleWorktrees(project.id)]
                }
            );
        }
    }
}

#[test]
fn selection_order_matches_visible_rows_including_channels_and_collapses() {
    let mut entry = project();
    let channel = ChannelId::new();
    entry.channels.push(SidebarChannel::new(
        channel,
        "Conversation".into(),
        false,
        None,
        false,
        0,
        false,
        1,
    ));
    let id = entry.id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = expanded_worktree_state();
    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(rows[0], SelectionRow::Project(id));
    assert_eq!(rows[1], SelectionRow::Channel(channel));
    assert!(matches!(rows[2], SelectionRow::Worktree(..)));
    state.apply(&SidebarAction::ToggleProject(id));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![SelectionRow::Project(id)]
    );
    assert_eq!(
        visible_selection_rows(&model, &state, true),
        vec![SelectionRow::Project(id)],
        "compact rail respects disclosure"
    );
    state.apply(&SidebarAction::SearchChanged("not-present".into()));
    assert!(visible_selection_rows(&model, &state, false).is_empty());
}

/// The rail draws the worktree the source-control panel is bound to as
/// current, so keyboard order reaches it too.
#[test]
fn compact_rail_keyboard_order_reaches_the_bound_worktree() {
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let worktree = &model.projects[0].worktrees[1];
    let row = SelectionRow::Worktree(project, worktree.id);
    let mut state = SidebarState::default();
    assert!(
        !visible_selection_rows(&model, &state, true).contains(&row),
        "an idle worktree is off the rail"
    );
    state.nav.followed_worktree = Some(ActiveWorktreeKey {
        project_id: project,
        worktree_id: worktree.id,
        canonical_path: worktree.path.clone(),
    });
    assert!(compact_rail_shows_worktree(&state.nav, project, worktree));
    assert!(visible_selection_rows(&model, &state, true).contains(&row));
}

/// Every rail row is one fixed cell whatever its status says, and nothing
/// it draws - glyph, count pill or spinner - leaves that cell. The rail's
/// old status slot let a count wrap under its icon and a spinner spill
/// over the next row.
#[test]
fn rail_cells_keep_one_size_and_their_badges_inside_it() {
    use cosmic::iced::Rectangle;
    fn assert_within(layout: Layout<'_>, cell: Rectangle, case: &str) {
        let bounds = layout.bounds();
        assert!(
            bounds.x >= cell.x - 0.01
                && bounds.y >= cell.y - 0.01
                && bounds.x + bounds.width <= cell.x + cell.width + 0.01
                && bounds.y + bounds.height <= cell.y + cell.height + 0.01,
            "{case}: {bounds:?} leaves the cell {cell:?}"
        );
        for child in layout.children() {
            assert_within(child, cell, case);
        }
    }
    let renderer = headless_renderer();
    let summaries = [
        AttentionSummary::default(),
        AttentionSummary {
            unread: 1,
            ..AttentionSummary::default()
        },
        AttentionSummary {
            unread: 120,
            working: 2,
            ..AttentionSummary::default()
        },
        AttentionSummary {
            waiting: 1,
            working: 1,
            ..AttentionSummary::default()
        },
        AttentionSummary {
            unread: 12,
            failed: 3,
            ..AttentionSummary::default()
        },
    ];
    for summary in summaries {
        let channel = SidebarChannel::new(
            ChannelId::new(),
            "Investigation".into(),
            summary.unread != 0,
            None,
            false,
            4,
            true,
            1,
        )
        .with_attention(summary);
        let case = format!("{summary:?}");
        let mut element = channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            false,
            true,
            Some(1),
            "",
            ChannelOffers::default(),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(rail::CELL_WIDTH, 400.0)),
        );
        assert_eq!(
            node.bounds().size(),
            Size::new(rail::CELL_WIDTH, rail::CELL_HEIGHT),
            "{case}"
        );
        let layout = Layout::new(&node);
        assert_within(layout, layout.bounds(), &case);
    }
}

#[test]
fn channel_hover_delete_targets_its_row_and_the_rail_cell_opens_it() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let channel = SidebarChannel::new(
        ChannelId::new(),
        "Investigation".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    );
    for (compact, modal) in [(false, false), (true, false), (false, true), (true, true)] {
        let renderer = headless_renderer();
        let mut element = channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            modal,
            compact,
            Some(1),
            "",
            ChannelOffers::default(),
        );
        let mut tree = Tree::new(&element);
        let width = if compact { rail::CELL_WIDTH } else { 240.0 };
        let viewport = Rectangle::with_size(Size::new(width, WORKTREE_ROW_HEIGHT));
        let limits = layout::Limits::new(Size::ZERO, viewport.size());
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let cursor = mouse::Cursor::Available(Point::new(width - 8.0, 16.0));
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: cursor.position().unwrap(),
            }),
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                cursor,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
        }
        // The rail has no hover delete: the whole cell opens the channel.
        assert_eq!(
            messages,
            if modal {
                Vec::new()
            } else if compact {
                vec![row_open(navigation::Current::Channel(&project(), &channel))]
            } else {
                vec![SidebarAction::DeleteChannel {
                    channel_id: channel.id,
                }]
            },
            "compact={compact}, modal={modal}"
        );
    }
}

/// Lays `element` out at `size` with the pointer at `hover`, then returns
/// the bounds of the control named `label` and of the unnamed glyphs drawn
/// inside it, as the accessibility tree publishes them.
fn icon_glyphs_in_control(
    mut element: Element<'_, SidebarAction>,
    size: Size,
    hover: cosmic::iced::Point,
    label: &str,
) -> (cosmic::iced::Rectangle, Vec<cosmic::iced::Rectangle>) {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(size);
    let limits = layout::Limits::new(Size::ZERO, size);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let cursor = mouse::Cursor::Available(hover);
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::CursorMoved { position: hover }),
        Layout::new(&node),
        cursor,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &viewport,
    );
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let nodes = element
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, cursor);
    let published: Vec<_> = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| {
            let rect = node.node().bounds()?;
            let bounds = Rectangle::new(
                Point::new(rect.x0 as f32, rect.y0 as f32),
                Size::new((rect.x1 - rect.x0) as f32, (rect.y1 - rect.y0) as f32),
            );
            Some((node.node().label().map(ToOwned::to_owned), bounds))
        })
        .collect();
    let control = published
        .iter()
        .find(|(name, _)| name.as_deref() == Some(label))
        .unwrap_or_else(|| panic!("{label} is published"))
        .1;
    let glyphs = published
        .iter()
        .filter(|(name, glyph)| {
            name.is_none()
                && *glyph != control
                && control.contains(glyph.position())
                && control.contains(Point::new(glyph.x + glyph.width, glyph.y + glyph.height))
        })
        .map(|(_, glyph)| *glyph)
        .collect();
    (control, glyphs)
}

/// What a channel row lays out at `width`, with the pointer over the row
/// or away from it.
struct ChannelRowLayout {
    /// The title's text, as laid out.
    title: Rectangle,
    /// Every text the row lays out, in the row's order.
    texts: Vec<(String, Rectangle)>,
    /// Every drawn leaf of the row's layout: glyphs, texts and spacers.
    leaves: Vec<Rectangle>,
    /// The delete button laid over the row's end.
    delete: Rectangle,
    /// What a click where the delete button appears does.
    end_click: Vec<SidebarAction>,
}

impl ChannelRowLayout {
    /// The count badge on the row's mark, if it draws one: every text but
    /// the title.
    fn badge(&self) -> Option<(&str, Rectangle)> {
        let mut others = self
            .texts
            .iter()
            .filter(|(_, bounds)| *bounds != self.title);
        let badge = others.next().map(|(text, bounds)| (text.as_str(), *bounds));
        assert!(
            others.next().is_none(),
            "a row draws its title and at most a badge: {:?}",
            self.texts
        );
        badge
    }
}

/// The texts and focusable controls an operation finds in a laid out
/// element.
#[derive(Default)]
struct TextsAndControls {
    texts: Vec<(String, Rectangle)>,
    controls: Vec<(Id, Rectangle)>,
}

impl cosmic::iced::advanced::widget::Operation for TextsAndControls {
    fn traverse(
        &mut self,
        visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        visit(self);
    }
    fn container(&mut self, _: Option<&Id>, _: Rectangle) {}
    fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
        self.texts.push((text.to_owned(), bounds));
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
    ) {
        if let Some(id) = id {
            self.controls.push((id.clone(), bounds));
        }
    }
}

/// The texts `element` lays out within `size`.
fn laid_out_texts(mut element: Element<'_, SidebarAction>, size: Size) -> Vec<(String, Rectangle)> {
    let renderer = headless_renderer();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, size),
    );
    let mut collect = TextsAndControls::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
    collect.texts
}

fn channel_row_layout(channel: &SidebarChannel, width: f32, hovered: bool) -> ChannelRowLayout {
    use cosmic::iced::{
        Event, Point,
        advanced::{Shell, clipboard},
        mouse,
    };
    fn leaves(layout: Layout<'_>, out: &mut Vec<Rectangle>) {
        let mut children = layout.children().peekable();
        if children.peek().is_none() {
            let bounds = layout.bounds();
            if bounds.width > 0.0 && bounds.height > 0.0 {
                out.push(bounds);
            }
        }
        for child in children {
            leaves(child, out);
        }
    }
    let mut element = channel_view(
        &project(),
        channel,
        Listing::Live,
        channel.attention,
        false,
        false,
        Some(1),
        "",
        ChannelOffers::default(),
    );
    let renderer = headless_renderer();
    let mut tree = Tree::new(&element);
    let size = Size::new(width, WORKTREE_ROW_HEIGHT);
    let limits = layout::Limits::new(Size::ZERO, size);
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    // Over the row's end, where its delete button shows.
    let at = Point::new(width - 8.0, WORKTREE_ROW_HEIGHT / 2.0);
    if hovered {
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &Rectangle::with_size(size),
        );
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
    }
    let mut collect = TextsAndControls::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
    let mut end_click = Vec::new();
    if hovered {
        for event in [
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(event),
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut end_click),
                &Rectangle::with_size(size),
            );
        }
    }
    let title = collect
        .texts
        .iter()
        .find(|(text, _)| *text == channel.title)
        .unwrap_or_else(|| panic!("{:?} is laid out", channel.title))
        .1;
    let delete = collect
        .controls
        .iter()
        .find(|(id, _)| *id == channel.delete_id)
        .expect("the row mounts its delete button")
        .1;
    let mut drawn = Vec::new();
    leaves(Layout::new(&node), &mut drawn);
    ChannelRowLayout {
        title,
        texts: collect.texts,
        leaves: drawn,
        delete,
        end_click,
    }
}

/// A channel titled `title` whose members are `agents` and `terminals`.
fn channel_with(
    title: &str,
    agents: &[(crate::agent::Provider, Standing)],
    terminals: usize,
) -> SidebarChannel {
    let mut members = ChannelMembers::default();
    for (provider, state) in agents {
        members.add_agent(*provider, *state);
    }
    for _ in 0..terminals {
        members.add_terminal();
    }
    SidebarChannel::new(
        ChannelId::new(),
        title.into(),
        false,
        None,
        false,
        1,
        true,
        1,
    )
    .with_members(members)
}

/// Claude Code at work with Codex, Oh My Pi and a terminal.
fn crowded(title: &str) -> SidebarChannel {
    use crate::agent::Provider;
    channel_with(
        title,
        &[
            (Provider::Claude, Standing::Working),
            (Provider::Codex, Standing::Idle),
            (Provider::Omp, Standing::Idle),
        ],
        1,
    )
}

/// Channels whose members are badged, with the count each badge holds: one
/// provider, mixed providers, many terminals.
fn badged_channels() -> Vec<(SidebarChannel, &'static str)> {
    use crate::agent::Provider;
    let claude = |state| (Provider::Claude, state);
    vec![
        (
            channel_with(
                "Release prep",
                &[
                    claude(Standing::Working),
                    claude(Standing::Idle),
                    claude(Standing::Idle),
                ],
                0,
            ),
            "3",
        ),
        (crowded("Channel switch perf"), "4"),
        (
            crowded("Investigate why switching channels stalls with many agents open"),
            "4",
        ),
        (channel_with("Shell farm", &[], 10), "9+"),
    ]
}

/// Hovering a channel row reveals its delete button over the row's end
/// rather than beside it, so at no sidebar width does the pointer entering
/// the row move its title or its mark's badge. The pointer rests where the
/// button shows, and a click there deletes the channel, so the hovered
/// layout is the one with the button showing.
#[test]
fn hovering_a_channel_row_moves_nothing_in_it() {
    for (channel, _) in badged_channels() {
        for width in (120..=360).step_by(2) {
            let width = width as f32;
            let resting = channel_row_layout(&channel, width, false);
            let hovered = channel_row_layout(&channel, width, true);
            assert_eq!(
                (resting.title, resting.badge()),
                (hovered.title, hovered.badge()),
                "{:?} at {width}px",
                channel.title
            );
            assert_eq!(
                hovered.end_click,
                vec![SidebarAction::DeleteChannel {
                    channel_id: channel.id
                }],
                "the pointer is over the row, and its delete button shows at {width}px"
            );
        }
    }
}

/// A channel's members are counted by a badge on its mark, before the
/// title, whatever their providers; nothing follows the title but the
/// row's status slot, so no member's face repeats after it and no "+N"
/// trails it.
#[test]
fn a_channels_member_count_is_a_badge_on_its_mark() {
    for (channel, count) in badged_channels() {
        for width in [180.0, 260.0, 360.0] {
            let row = channel_row_layout(&channel, width, false);
            let (badge, bounds) = row
                .badge()
                .unwrap_or_else(|| panic!("{:?} is badged", channel.title));
            assert_eq!(badge, count, "{:?}", channel.title);
            assert!(
                bounds.x + bounds.width < row.title.x,
                "{:?}: on the mark, before the title: {bounds:?} {:?}",
                channel.title,
                row.title
            );
            for leaf in &row.leaves {
                assert!(
                    leaf.x < row.title.x || *leaf == row.title || leaf.x >= row.delete.x,
                    "{:?} at {width}px: {leaf:?} is drawn after the title {:?}",
                    channel.title,
                    row.title
                );
            }
        }
    }
}

fn left_fact(words: &str, detail: Option<&str>) -> crate::chat::unfinished::Fact {
    crate::chat::unfinished::Fact {
        kind: String::new(),
        words: words.into(),
        unfinished: true,
        at_ms: None,
        detail: detail.map(str::to_owned),
        restarted_at_ms: None,
        pull_request: None,
    }
}

/// What a row says of a stopped chat that `words` say was left unfinished.
fn left_words(words: &str, detail: Option<&str>) -> Option<Unfinished> {
    Unfinished::of([&left_fact(words, detail)])
}

/// An agent out of usage goes on by itself or waits for the person. Its
/// row's mark says so and its tooltip says until when: the words never stand
/// beside the mark to take the title's room. It is counted once and offers
/// nothing to settle.
#[test]
fn a_row_marks_an_agent_out_of_usage_and_its_tooltip_says_until_when() {
    let limit = crate::agent_execution::directory::UsageLimit {
        summary: "Claude weekly limit reached".into(),
        reset: None,
        resets_at: Some(1_800_003_600),
    };
    let now = 1_800_000_000_000;
    let provider = crate::agent::Provider::Claude;
    let fact = crate::usage_limit::limit_fact(&limit, provider, now).unwrap();
    assert_eq!(
        Some(&fact.words),
        crate::usage_limit::out_of_usage(&limit, provider, now).as_ref()
    );
    let left = Unfinished::of([&fact]).unwrap();
    let attention = AttentionSummary::card(Some(crate::agent::ActivityState::Working), false, None)
        .limited(true);
    assert_eq!(attention.state(), Some(AttentionState::Limited));
    assert!(!Unfinished::shows(Some(&left), attention));
    assert!(
        left.described
            .to_lowercase()
            .contains(&fact.words.to_lowercase()),
        "{:?}",
        left.described
    );
    assert_eq!(Unfinished::news(Some(&left), attention), "");
    assert!(!left.settles);
    // Nor does another stop's mark, whichever is first.
    let both = [left_fact("cut off", None), fact.clone()];
    let both = Unfinished::of(&both).unwrap();
    assert!(both.settles);
    assert!(!Unfinished::shows(Some(&both), attention));
    // A stop that has no mark of its own has the one for what may be
    // unfinished, but being out of usage never does.
    let rest = AttentionSummary::default();
    let refused = left_words("start refused", None);
    assert!(Unfinished::shows(refused.as_ref(), rest));
    assert!(!Unfinished::shows(Some(&left), rest));
}

/// A failure that both the members and the line on what stopped them tell is
/// taken off the row's count once, so another chat's stays told.
#[test]
fn a_failure_told_twice_hides_no_other() {
    use crate::agent::{Provider, standing::Failure};
    let mut fact = left_fact("the agent stopped", None);
    fact.kind = crate::chat::unfinished::FAILED.into();
    let failing = |count| AttentionSummary {
        failed: count,
        ..AttentionSummary::default()
    };
    let row = |count| {
        channel_with(
            "Release prep",
            &[(Provider::Claude, Standing::Failed(Failure::Failed))],
            0,
        )
        .with_unfinished(Unfinished::of([&fact]))
        .with_attention(failing(count))
        .tooltip
    };
    assert!(!row(1).contains("1 chat failed"), "{}", row(1));
    assert!(row(2).contains("1 chat failed"), "{}", row(2));
}

/// `channel` with a stopped chat that `words` say was left unfinished.
fn left_unfinished(channel: SidebarChannel, words: &str, detail: Option<&str>) -> SidebarChannel {
    channel.with_unfinished(left_words(words, detail))
}

/// What a channel left unfinished is one mark at its row's end, never words
/// that would take the title's room, and only at rest: an agent at work
/// there, or one that waits on the person or a usage limit, or a run whose
/// outcome is unknown, has the end instead.
#[test]
fn what_a_channel_left_unfinished_is_one_mark_at_rest() {
    let one = AttentionSummary::default;
    let cases = [
        (one(), true),
        (AttentionSummary { unread: 2, ..one() }, true),
        (
            AttentionSummary {
                working: 1,
                ..one()
            },
            false,
        ),
        (
            AttentionSummary {
                waiting: 1,
                ..one()
            },
            false,
        ),
        (
            AttentionSummary {
                limited: 1,
                ..one()
            },
            false,
        ),
        (
            AttentionSummary {
                unconfirmed: 1,
                ..one()
            },
            false,
        ),
    ];
    let left = left_words("cut off", None);
    for (attention, marks) in cases {
        assert_eq!(
            Unfinished::shows(left.as_ref(), attention),
            marks,
            "{attention:?}"
        );
        let quiet = channel_with("Release prep", &[], 1).with_attention(attention);
        let row = left_unfinished(quiet.clone(), "cut off", None);
        for width in [EXPANDED_WIDTH_MIN, DEFAULT_EXPANDED_WIDTH] {
            let with = channel_row_layout(&row, width, false);
            assert!(
                !with.texts.iter().any(|(text, _)| text == "cut off"),
                "{attention:?} at {width}px says it in words"
            );
            // One mark is as wide as any other, so the title loses its room
            // only where the row had no mark at all.
            let without = channel_row_layout(&quiet, width, false);
            let gives_way = with.title.width < without.title.width - 0.5;
            assert_eq!(
                gives_way,
                attention.state().is_none(),
                "{attention:?} at {width}px"
            );
        }
    }
}

/// The row's tooltip and name say all of it, whether or not the row has
/// room or another state shows in its place.
#[test]
fn a_channels_tooltip_and_name_say_what_it_left_unfinished() {
    let channel = left_unfinished(
        crowded("Channel switch perf"),
        "cut off",
        Some("1 command was still running: Run host tests"),
    );
    let said = "Cut off. 1 command was still running: Run host tests";
    assert!(channel.tooltip.contains(said), "{:?}", channel.tooltip);
    assert!(
        channel.accessible_name_for_test().contains(said),
        "{}",
        channel.accessible_name_for_test()
    );
}

/// Only a row that speaks for unfinished work offers to settle it, only a
/// worktree's with news to read it, and only a channel's with closed tabs to
/// reopen them.
#[test]
fn a_row_offers_to_settle_and_read_what_it_shows() {
    use super::project_list::{MARK_DONE_LABEL, MARK_READ_LABEL, REOPEN_TABS_LABEL};
    let row = |unfinished: bool| {
        let channel = channel_with("Release prep", &[], 1);
        let channel = if unfinished {
            left_unfinished(channel, "crashed", None)
        } else {
            channel
        };
        let element = channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            false,
            false,
            Some(1),
            "",
            ChannelOffers::default(),
        );
        (channel.id, chosen_in_menu(element, MARK_DONE_LABEL))
    };
    assert_eq!(row(false).1, None);
    let (channel, sent) = row(true);
    assert_eq!(
        sent.expect("the menu offers it").last(),
        Some(&SidebarAction::MarkDone(SelectionRow::Channel(channel)))
    );

    let reopen = |closed_tabs| {
        let channel = channel_with("Release prep", &[], 1);
        let element = channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            false,
            false,
            Some(1),
            "",
            ChannelOffers {
                closed_tabs,
                ..Default::default()
            },
        );
        (channel.id, chosen_in_menu(element, REOPEN_TABS_LABEL))
    };
    assert_eq!(reopen(false).1, None);
    let (channel, sent) = reopen(true);
    assert_eq!(
        sent.expect("the menu offers it").last(),
        Some(&SidebarAction::ReopenTabs(channel))
    );

    let (project, worktree) = (project_id(17), worktree(1, "feature", false).id);
    let checkout = |unread, unfinished| {
        context_controls(
            widget::Space::new().width(900).height(900),
            project,
            Some(worktree),
            false,
            true,
            true,
            GitHubOffer::Absent,
            ProjectMenus::default(),
            Some(1),
            RowOffers { unread, unfinished },
        )
    };
    assert_eq!(
        chosen_in_menu(checkout(false, false), MARK_DONE_LABEL),
        None
    );
    let unread = [SidebarAction::MarkWorktreeRead(project, worktree)];
    let done = [SidebarAction::MarkDone(SelectionRow::Worktree(
        project, worktree,
    ))];
    for (offers, label, sent) in [
        ((false, false), MARK_READ_LABEL, None),
        ((true, false), MARK_READ_LABEL, Some(&unread[..])),
        ((true, false), MARK_DONE_LABEL, None),
        ((false, true), MARK_DONE_LABEL, Some(&done[..])),
        ((true, true), MARK_READ_LABEL, Some(&unread[..])),
        ((true, true), MARK_DONE_LABEL, Some(&done[..])),
    ] {
        let menu = checkout(offers.0, offers.1);
        assert_eq!(chosen_in_menu(menu, label).as_deref(), sent, "{offers:?}");
    }
}

/// A Folder's root has no row, so its header says what a chat there left
/// unfinished and settles it. A folded header says what every row it hides
/// would, and leaves settling that to those rows.
#[test]
fn a_header_says_what_chats_without_a_row_of_their_own_left_unfinished() {
    use super::project_list::MARK_DONE_LABEL;
    use cosmic::iced::{Point, advanced::mouse};
    let mut sidebar = Sidebar::roomy();
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let key = folder.folder_key().unwrap();
    let folder_name = format!("Project {}", folder.name);
    *sidebar.model.projects = vec![folder];
    let marked = |sidebar: &mut Sidebar, name: &str| {
        let (rows, _) = sidebar.attention_frame();
        let said = format!("{name}, Cut off");
        rows.iter()
            .filter(|(row, _)| row.starts_with(&said))
            .count()
    };
    let tell = |sidebar: &mut Sidebar, row| {
        let left = left_words("cut off", None).unwrap();
        sidebar.state.set_row_unfinished([(row, left)].into());
    };
    assert_eq!(marked(&mut sidebar, &folder_name), 0);
    tell(
        &mut sidebar,
        ChatRow::Worktree(key.project_id, key.worktree_id),
    );
    assert_eq!(marked(&mut sidebar, &folder_name), 1);
    let (rows, _) = sidebar.attention_frame();
    let [left, top, right, bottom] = rows
        .iter()
        .find(|(row, _)| row.starts_with(&folder_name))
        .expect("the header shows")
        .1;
    let header = Point::new((left + right) as f32 / 2.0, (top + bottom) as f32 / 2.0);
    sidebar.click(mouse::Button::Right, header);
    sidebar.feed(
        &[cosmic::iced::Event::Window(
            cosmic::iced::window::Event::RedrawRequested(std::time::Instant::now()),
        )],
        header,
    );
    let entry = sidebar.menu_entry(MARK_DONE_LABEL).0.center();
    sidebar.move_to(entry);
    assert_eq!(
        sidebar.click(mouse::Button::Left, entry),
        [SidebarAction::MarkDone(SelectionRow::Worktree(
            key.project_id,
            key.worktree_id
        ))]
    );

    let mut sidebar = Sidebar::roomy();
    let repository = project();
    let id = repository.id;
    let repository_name = format!("Project {}", repository.name);
    *sidebar.model.projects = vec![repository];
    tell(&mut sidebar, ChatRow::Project(id));
    assert_eq!(marked(&mut sidebar, &repository_name), 0, "its rows say it");
    sidebar.state.apply(&SidebarAction::ToggleProject(id));
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter()
            .any(|(row, _)| row.starts_with(&repository_name) && row.ends_with(", Cut off")),
        "{rows:?}"
    );
}

/// One member is its mark alone: a badge saying "1" would say nothing the
/// mark does not.
#[test]
fn a_channel_of_one_member_draws_no_badge() {
    use crate::agent::Provider;
    for channel in [
        channel_with("Release prep", &[(Provider::Claude, Standing::Working)], 0),
        channel_with("Shell", &[], 1),
    ] {
        let row = channel_row_layout(&channel, 260.0, false);
        assert_eq!(row.badge(), None, "{:?}", channel.title);
    }
}

/// The tooltip and the accessible name still list every member, which the
/// badge only counts.
#[test]
fn a_channels_tooltip_and_name_list_every_member() {
    let channel = crowded("Channel switch perf");
    let members = "Claude Code, working; Oh My Pi, idle; Codex, idle; Terminal";
    assert!(channel.tooltip.contains(members), "{:?}", channel.tooltip);
    let names = accessible_names(
        &headless_renderer(),
        channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            false,
            false,
            Some(1),
            "",
            ChannelOffers::default(),
        ),
    );
    assert!(names.iter().any(|name| name.contains(members)), "{names:?}");
}

/// A channel's title runs to the row's end at rest: the row keeps no room
/// for an indicator it does not have, nor for the delete control a hover
/// lays over its end. That control covers the title's end, and nothing
/// before it, such as the mark's badge.
#[test]
fn a_channel_title_reaches_the_row_end_under_its_delete() {
    for (channel, _) in badged_channels() {
        for width in (120..=360).step_by(2) {
            let width = width as f32;
            let content_end = width - ROW_GUTTER;
            let resting = channel_row_layout(&channel, width, false);
            assert!(
                (resting.title.x + resting.title.width - content_end).abs() < 0.5,
                "{:?} at {width}px: {:?} stops short of {content_end}",
                channel.title,
                resting.title
            );
            let row = channel_row_layout(&channel, width, true);
            assert!(
                row.delete.x < row.title.x + row.title.width,
                "{:?} at {width}px: the delete {:?} is beside the title {:?}, not over it",
                channel.title,
                row.delete,
                row.title
            );
            if let Some((_, badge)) = row.badge() {
                assert!(
                    badge.x + badge.width <= row.delete.x - END_CONTROLS_LEAD,
                    "{:?} at {width}px: the badge {badge:?} runs under {:?}",
                    channel.title,
                    row.delete
                );
            }
        }
    }
}

/// An indicator ends a channel's title where it starts, a gutter before
/// it, and the title takes the rest: whether the row is working or has
/// unread news changes only how far the title reaches, never where the
/// title or the indicator starts.
#[test]
fn an_indicator_ends_a_channel_title_without_moving_it() {
    let title = "Investigate why switching channels stalls with many agents open";
    let idle = SidebarChannel::new(
        ChannelId::new(),
        title.into(),
        false,
        None,
        false,
        1,
        true,
        1,
    );
    let working = SidebarChannel::new(
        ChannelId::new(),
        title.into(),
        false,
        Some(crate::agent::ActivityState::Working),
        false,
        1,
        true,
        1,
    );
    let mut unread = idle.clone();
    unread.attention.unread = 3;
    for width in [180.0, 260.0, 360.0] {
        let resting = channel_row_layout(&idle, width, false).title;
        for (case, channel) in [("working", &working), ("unread", &unread)] {
            let row = channel_row_layout(channel, width, false);
            assert_eq!(
                (row.title.x, row.title.y),
                (resting.x, resting.y),
                "{case} at {width}px"
            );
            let indicator_start = width - ROW_GUTTER - ROW_STATUS_WIDTH;
            assert!(
                (row.title.x + row.title.width - (indicator_start - ROW_GUTTER)).abs() < 0.5,
                "{case} at {width}px: the title {:?} ends a gutter before the indicator \
                 at {indicator_start}",
                row.title
            );
        }
    }
}

/// A badged channel's title sits on the same pixel row as an unbadged
/// title, rather than between two, where it would be drawn blurred.
#[test]
fn a_channel_title_keeps_its_line_beside_a_badge() {
    use crate::agent::Provider;
    let title = "Diff follows editor font";
    let plain = SidebarChannel::new(
        ChannelId::new(),
        title.into(),
        false,
        None,
        false,
        1,
        true,
        1,
    );
    let badged = channel_with(
        title,
        &[
            (Provider::Claude, Standing::Working),
            (Provider::Codex, Standing::Idle),
        ],
        0,
    );
    let alone = channel_row_layout(&plain, 260.0, false).title;
    let beside = channel_row_layout(&badged, 260.0, false);
    assert!(beside.badge().is_some());
    assert_eq!(
        (alone.y, alone.height),
        (beside.title.y, beside.title.height),
        "{alone:?} {:?}",
        beside.title
    );
}

/// The workspace switcher leads a channel's row with the sidebar row's
/// mark, so it carries the same count badge, and a lone member none.
#[test]
fn a_channel_mark_elsewhere_carries_the_rows_badge() {
    use crate::agent::Provider;
    let badge = |channel: &SidebarChannel| {
        laid_out_texts(
            workspace_mark(WorkspaceMark::Channel(Some(channel)), RowInk::Full),
            Size::new(ROW_ICON_WIDTH, WORKTREE_ROW_HEIGHT),
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
    };
    for (channel, count) in badged_channels() {
        assert_eq!(badge(&channel), vec![count], "{:?}", channel.title);
    }
    let lone = channel_with("Release prep", &[(Provider::Claude, Standing::Working)], 0);
    assert!(badge(&lone).is_empty());
}

fn assert_glyph_centered(
    label: &str,
    control: cosmic::iced::Rectangle,
    glyphs: &[cosmic::iced::Rectangle],
) {
    let [glyph] = glyphs else {
        panic!("{label}: expected one glyph inside {control:?}, found {glyphs:?}");
    };
    let (glyph, control) = (glyph.center(), control.center());
    assert!(
        (glyph.x - control.x).abs() <= 0.5 && (glyph.y - control.y).abs() <= 0.5,
        "{label}: glyph centered at {glyph:?}, but its hit area is centered at {control:?}"
    );
}

#[test]
fn row_quick_delete_centers_its_glyph_in_the_whole_hit_area() {
    let channel = SidebarChannel::new(
        ChannelId::new(),
        "WhatsApp conversation export".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    );
    let label = "Delete channel WhatsApp conversation export";
    let width = 240.0;
    let hover = cosmic::iced::Point::new(width - 8.0, WORKTREE_ROW_HEIGHT / 2.0);
    let (control, glyphs) = icon_glyphs_in_control(
        channel_view(
            &project(),
            &channel,
            Listing::Live,
            channel.attention,
            false,
            false,
            Some(1),
            "",
            ChannelOffers::default(),
        ),
        Size::new(width, WORKTREE_ROW_HEIGHT),
        hover,
        label,
    );
    assert_eq!(
        control.width, ICON_CONTROL_SIZE,
        "the hit area keeps its reserved slot"
    );
    assert_glyph_centered(label, control, &glyphs);

    let mut worktree = worktree(3, "feature", false);
    let mut pr = project().pull_requests.remove(0);
    pr.state = Some(WorktreePullRequestState::Merged);
    worktree.set_pull_request(pr);
    let (control, glyphs) = icon_glyphs_in_control(
        worktree_view(
            &project(),
            &worktree,
            false,
            None,
            false,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            WorktreeRowState::default(),
            false,
            Some(1),
            "",
            true,
        ),
        Size::new(240.0, WORKTREE_ROW_HEIGHT),
        cosmic::iced::Point::new(232.0, WORKTREE_ROW_HEIGHT / 2.0),
        "Delete merged worktree feature",
    );
    assert_glyph_centered("Delete merged worktree feature", control, &glyphs);
}

#[test]
fn worktree_changes_icons_can_be_hidden_without_hiding_activity() {
    let renderer = headless_renderer();
    let mut worktree = worktree(3, "feature", false);
    worktree.chrome.dirty_badge = Some("3 changed files".into());
    fn badge_count(node: &layout::Node) -> usize {
        usize::from(
            node.children().is_empty()
                && node.bounds().size()
                    == Size::new(f32::from(ROW_ICON_SIZE), f32::from(ROW_ICON_SIZE)),
        ) + node.children().iter().map(badge_count).sum::<usize>()
    }
    {
        let compact = false;
        let row = |show| {
            worktree_view(
                &project(),
                &worktree,
                false,
                None,
                false,
                GitHubOffer::Absent,
                ProjectMenus::default(),
                WorktreeRowState::default(),
                compact,
                None,
                "",
                show,
            )
        };
        let counts = [true, false].map(|show| {
            let mut element = row(show);
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(380.0, WORKTREE_ROW_HEIGHT)),
            );
            badge_count(&node)
        });
        assert_eq!(
            counts[0],
            counts[1] + 1,
            "only the changes badge is removed"
        );
        assert_eq!(
            accessible_names(&renderer, row(true)),
            accessible_names(&renderer, row(false)),
            "dirty status remains available to assistive technology"
        );
        assert!(
            attention_indicator::<SidebarAction>(AttentionSummary::card(None, true, None))
                .is_some()
        );
    }
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    let before = sidebar_props(&model, &state);
    state.set_show_worktree_changes_icons(false);
    assert_ne!(before, sidebar_props(&model, &state));
}

#[test]
fn only_merged_nonprimary_worktree_rows_expose_delete_quick_action() {
    let renderer = headless_renderer();
    let mut worktree = worktree(3, "feature", false);
    let mut pr = project().pull_requests.remove(0);
    for (state, primary, expected) in [
        (WorktreePullRequestState::Open, false, false),
        (WorktreePullRequestState::Closed, false, false),
        (WorktreePullRequestState::Merged, true, false),
        (WorktreePullRequestState::Merged, false, true),
    ] {
        pr.state = Some(state);
        worktree.set_pull_request(pr.clone());
        let mut element = worktree_view(
            &project(),
            &worktree,
            primary,
            None,
            false,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            WorktreeRowState::default(),
            false,
            Some(1),
            "",
            true,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(240.0, WORKTREE_ROW_HEIGHT)),
        );
        let nodes = element.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            cosmic::iced::mouse::Cursor::Unavailable,
        );
        let has_delete = nodes.root().iter().chain(nodes.children()).any(|node| {
            node.node()
                .label()
                .is_some_and(|name| name == "Delete merged worktree feature")
        });
        assert_eq!(has_delete, expected, "{state:?}, primary={primary}");
    }
}

#[test]
fn row_selection_is_explicit_and_delete_targets_the_focused_row_unless_selected() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    let renderer = headless_renderer();
    let row = SelectionRow::Project(project_id(1));
    let state = SidebarState::default();
    let mut element = RowInteraction::selectable(
        button::custom(design::body("Project"))
            .id(selection_row_focus_id(row))
            .name("Project")
            .width(120)
            .height(32)
            .on_press(SidebarAction::OpenRepositoryPicker)
            .into(),
        row,
        &state.nav,
        true,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(120.0, 32.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let key = || {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Delete),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Delete),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Delete),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    let dispatch =
        |element: &mut Element<'_, SidebarAction>, tree: &mut Tree, event: Event, point: Point| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(point),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
    let target = Point::new(30.0, 16.0);
    assert!(
        dispatch(&mut element, &mut tree, key(), target).is_empty(),
        "editor focus must not delete rows"
    );
    dispatch(
        &mut element,
        &mut tree,
        Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::CTRL)),
        target,
    );
    assert_eq!(
        dispatch(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            target,
        ),
        vec![SidebarAction::SelectRows {
            row,
            intent: SelectionIntent::Toggle
        }]
    );
    assert!(
        dispatch(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            target,
        )
        .is_empty()
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(selection_row_focus_id(row)),
    );
    assert_eq!(
        dispatch(&mut element, &mut tree, key(), target),
        vec![SidebarAction::DeleteRow(row)],
        "a focused row outside the selection is its own target"
    );
    let mut held = key();
    if let Event::Keyboard(keyboard::Event::KeyPressed { repeat, .. }) = &mut held {
        *repeat = true;
    }
    assert!(
        dispatch(&mut element, &mut tree, held, target).is_empty(),
        "one press deletes once, however long it is held"
    );
    assert!(
        dispatch(
            &mut element,
            &mut tree,
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            }),
            target,
        )
        .is_empty(),
        "Escape with nothing selected is left for the rest of the window"
    );
    dispatch(
        &mut element,
        &mut tree,
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::empty(),
        )),
        target,
    );
    let down = || Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    let up = || Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    assert!(
        dispatch(&mut element, &mut tree, down(), target).is_empty(),
        "press leaves selection alone"
    );
    let outside = Point::new(target.x, viewport.height + 5.0);
    assert!(
        dispatch(&mut element, &mut tree, up(), outside).is_empty(),
        "releasing outside the row leaves selection alone"
    );
    assert!(dispatch(&mut element, &mut tree, down(), target).is_empty());
    assert_eq!(
        dispatch(&mut element, &mut tree, up(), target),
        vec![SidebarAction::OpenRepositoryPicker],
        "one activation is delivered on a completed ordinary click"
    );

    // The same focused row, now a member of the selection, deletes the
    // whole selection instead.
    let mut selected = SidebarState::default();
    selected.select_rows(row, SelectionIntent::Toggle, &[row]);
    let mut element = RowInteraction::selectable(
        button::custom(design::body("Project"))
            .id(selection_row_focus_id(row))
            .width(120)
            .height(32)
            .on_press(SidebarAction::OpenRepositoryPicker)
            .into(),
        row,
        &selected.nav,
        true,
    );
    let mut tree = Tree::new(&element);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(selection_row_focus_id(row)),
    );
    assert_eq!(
        dispatch(&mut element, &mut tree, key(), target),
        vec![SidebarAction::DeleteSelectedRows]
    );
}

/// Resting on one of a row's actions opens that action's tooltip alone.
/// Beside it, the row's own opens.
#[test]
fn a_row_and_its_actions_show_one_tooltip_at_a_time() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse, window,
    };
    use std::time::{Duration, Instant};
    let button = |name: &'static str, width: f32, enabled: bool| {
        button::custom(design::body(name))
            .name(name)
            .width(width)
            .height(32)
            .on_press_maybe(enabled.then_some(SidebarAction::OpenRepositoryPicker))
    };
    let renderer = headless_renderer();
    // An unavailable action says nothing, or why it is unavailable.
    let mut element = RowInteraction::actions(
        crate::interaction::tooltip(button("Collapse", 300.0, true), "Collapse"),
        widget::container(widget::row::with_children(vec![
            crate::interaction::disabled_tooltip(button("Push", 32.0, false), "Pushing…"),
            crate::interaction::tooltip(button("Stage", 32.0, false), "Stage"),
            crate::interaction::tooltip(button("Discard", 32.0, true), "Discard"),
        ]))
        .align_right(Length::Fill)
        .into(),
        0.0,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(300.0, 32.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut now = Instant::now();
    let mut rest = |at: Point| {
        now += Duration::from_secs(2);
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Window(window::Event::RedrawRequested(now)),
        ] {
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
        }
        let open = |child: usize| crate::interaction::open_tooltips(&tree.children[child]);
        (open(0), open(1))
    };
    assert_eq!(rest(Point::new(20.0, 16.0)), (1, 0), "on the row");
    assert_eq!(rest(Point::new(284.0, 16.0)), (0, 1), "on its action");
    assert_eq!(rest(Point::new(20.0, 16.0)), (1, 0), "back on the row");
    assert_eq!(rest(Point::new(252.0, 16.0)), (0, 0), "on a disabled one");
    assert_eq!(rest(Point::new(190.0, 16.0)), (1, 0), "beside the actions");
    assert_eq!(rest(Point::new(220.0, 16.0)), (0, 1), "on one saying why");
}

/// Tab onto a row, and on to its action, opens the tooltip of the one that
/// has the keyboard and of nothing else (#6572).
#[test]
fn tab_opens_the_tooltip_of_the_focused_row_or_action() {
    use cosmic::iced::{
        Event, Rectangle,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse, window,
    };
    use std::time::{Duration, Instant};
    let control = |name: &'static str, width: f32| {
        crate::interaction::tooltip(
            button::custom(design::body(name))
                .id(cosmic::widget::Id::new(name))
                .name(name)
                .width(width)
                .height(32)
                .on_press(SidebarAction::OpenRepositoryPicker),
            name,
        )
    };
    let renderer = headless_renderer();
    let mut element = RowInteraction::actions(
        control("Collapse", 200.0),
        widget::container(control("Discard", 32.0))
            .align_right(Length::Fill)
            .into(),
        0.0,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(200.0, 32.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let tab = keyboard::Key::Named(keyboard::key::Named::Tab);
    let mut tab_to = |name: &'static str| {
        let update = |tree: &mut Tree, element: &mut Element<'_, SidebarAction>, event| {
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut Vec::new()),
                &viewport,
            );
        };
        let pressed = Event::Keyboard(keyboard::Event::KeyPressed {
            key: tab.clone(),
            modified_key: tab.clone(),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        update(&mut tree, &mut element, pressed);
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(cosmic::widget::Id::new(name)),
        );
        let now = Instant::now();
        for after in [Duration::ZERO, Duration::from_secs(2)] {
            let frame = Event::Window(window::Event::RedrawRequested(now + after));
            update(&mut tree, &mut element, frame);
        }
        let open = |child: usize| crate::interaction::open_tooltips(&tree.children[child]);
        (open(0), open(1))
    };
    assert_eq!(tab_to("Collapse"), (1, 0));
    assert_eq!(tab_to("Discard"), (0, 1));
    assert_eq!(tab_to("Collapse"), (1, 0));
}

#[test]
fn a_row_without_focus_pointer_or_menu_leaves_keys_alone() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    let renderer = headless_renderer();
    let row = SelectionRow::Project(project_id(1));
    let state = SidebarState::default();
    let mut element = RowInteraction::selectable(
        button::custom(design::body("Project"))
            .id(selection_row_focus_id(row))
            .name("Project")
            .width(120)
            .height(32)
            .on_press(SidebarAction::OpenRepositoryPicker)
            .into(),
        row,
        &state.nav,
        true,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(120.0, 32.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let press = |key: keyboard::Key, code: keyboard::key::Code| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Code(code),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    let delete = || {
        press(
            keyboard::Key::Named(keyboard::key::Named::Delete),
            keyboard::key::Code::Delete,
        )
    };
    let typed = || {
        press(
            keyboard::Key::Character("a".into()),
            keyboard::key::Code::KeyA,
        )
    };
    let dispatch = |element: &mut Element<'_, SidebarAction>,
                    tree: &mut Tree,
                    event: Event,
                    cursor: mouse::Cursor| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    };
    let away = mouse::Cursor::Unavailable;
    let walks = || super::row_interaction::FOCUS_WALKS.with(std::cell::Cell::get);

    // Typing elsewhere, such as into a composer, neither walks the row's
    // controls nor reaches them, in view or not, rebuilt or not.
    dispatch(&mut element, &mut tree, typed(), away);
    let before = walks();
    for _ in 0..3 {
        element.as_widget_mut().diff(&mut tree);
        assert!(dispatch(&mut element, &mut tree, typed(), away).is_empty());
        assert!(dispatch(&mut element, &mut tree, delete(), away).is_empty());
    }
    assert_eq!(walks(), before, "an idle row walked its controls for a key");

    // Nor does a shortcut, which moves focus to no control of a row's.
    let mut shortcut = press(
        keyboard::Key::Named(keyboard::key::Named::ArrowDown),
        keyboard::key::Code::ArrowDown,
    );
    if let Event::Keyboard(keyboard::Event::KeyPressed { modifiers, .. }) = &mut shortcut {
        *modifiers = keyboard::Modifiers::ALT;
    }
    dispatch(&mut element, &mut tree, shortcut, away);
    assert_eq!(
        walks(),
        before,
        "an idle row walked its controls for Alt+Down"
    );

    // A key that moves focus still reaches its controls: the tooltip of the
    // one it moves focus to watches for it, to open for a key's focus.
    let down = press(
        keyboard::Key::Named(keyboard::key::Named::ArrowDown),
        keyboard::key::Code::ArrowDown,
    );
    dispatch(&mut element, &mut tree, down, away);
    assert!(walks() > before, "a focus-moving key skipped an idle row");

    // A modifier change still reaches it, for the click it modifies.
    dispatch(
        &mut element,
        &mut tree,
        Event::Keyboard(keyboard::Event::ModifiersChanged(keyboard::Modifiers::CTRL)),
        away,
    );
    let target = mouse::Cursor::Available(Point::new(30.0, 16.0));
    assert_eq!(
        dispatch(
            &mut element,
            &mut tree,
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            target,
        ),
        vec![SidebarAction::SelectRows {
            row,
            intent: SelectionIntent::Toggle
        }],
        "a Ctrl held while the pointer was elsewhere modifies the click"
    );
    dispatch(
        &mut element,
        &mut tree,
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        target,
    );
    dispatch(
        &mut element,
        &mut tree,
        Event::Keyboard(keyboard::Event::ModifiersChanged(
            keyboard::Modifiers::empty(),
        )),
        away,
    );

    // An operation that moves no focus, such as one that scrolls a chat,
    // leaves the row's controls alone once it is known they have none.
    let mut operate = |tree: &mut Tree, target| {
        element.as_widget_mut().operate(
            tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(target),
        );
    };
    let elsewhere = || cosmic::widget::Id::new("composer");
    operate(&mut tree, elsewhere());
    let before = walks();
    operate(&mut tree, elsewhere());
    assert_eq!(walks(), before, "an operation elsewhere walked an idle row");

    // Focus moved in by an operation, as keyboard navigation moves it, keeps
    // the row's keys with the pointer away and after a rebuild.
    operate(&mut tree, selection_row_focus_id(row));
    assert!(walks() > before, "the row found the focus moved into it");
    element.as_widget_mut().diff(&mut tree);
    assert_eq!(
        dispatch(&mut element, &mut tree, delete(), away),
        vec![SidebarAction::DeleteRow(row)],
        "a focused row hears its keys wherever the pointer is"
    );

    // A group doesn't track focus itself and passes keys on to its members,
    // so its focused row still hears them.
    let member = RowInteraction::selectable(
        button::custom(design::body("Project"))
            .id(selection_row_focus_id(row))
            .name("Project")
            .width(120)
            .height(32)
            .on_press(SidebarAction::OpenRepositoryPicker)
            .into(),
        row,
        &state.nav,
        true,
    );
    let mut group = RowInteraction::group(
        design::body("Header").into(),
        member,
        super::row_interaction::StickyViewport::default(),
    );
    let mut group_tree = Tree::new(&group);
    let group_viewport = Rectangle::with_size(Size::new(120.0, 64.0));
    let group_node = group.as_widget_mut().layout(
        &mut group_tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, group_viewport.size()),
    );
    group.as_widget_mut().operate(
        &mut group_tree,
        Layout::new(&group_node),
        &renderer,
        &mut operation::focusable::focus::<()>(selection_row_focus_id(row)),
    );
    group.as_widget_mut().diff(&mut group_tree);
    let mut messages = Vec::new();
    group.as_widget_mut().update(
        &mut group_tree,
        &delete(),
        Layout::new(&group_node),
        away,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &group_viewport,
    );
    assert_eq!(
        messages,
        vec![SidebarAction::DeleteRow(row)],
        "a group kept a key from its focused row"
    );
}

/// Unvisited history candidates follow sidebar order, worktrees before
/// channels, and are not narrowed by a transient filter.
#[test]
fn the_workspace_cycle_follows_the_order_the_sidebar_lists() {
    let mut entry = project();
    let mut root = worktree(10, "main", false);
    root.path = entry.repository.clone();
    let mut older = worktree(11, "z-old", false);
    older.created_at_unix_ms = Some(100);
    let mut newer = worktree(12, "a-new", false);
    newer.created_at_unix_ms = Some(200);
    entry.worktrees = vec![older, root, newer].into();
    let first = ChannelId::new();
    let second = ChannelId::new();
    entry.channels = vec![
        SidebarChannel::new(first, "First".into(), false, None, false, 1, true, 1),
        SidebarChannel::new(second, "Second".into(), false, None, false, 1, true, 2),
    ];
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    state.nav.filter = SidebarFilter::Attention;

    let cycle = workspace_cycle(&model, &state);
    let id = |id| WorktreeId::from_uuid(Uuid::from_u128(id));
    let worktrees = cycle
        .iter()
        .filter_map(|action| match action {
            SidebarAction::OpenWorktree { worktree_id, .. } => Some(*worktree_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    // The primary worktree pins to the top, then newest first.
    assert_eq!(worktrees, vec![id(10), id(12), id(11)]);
    let channels = cycle
        .iter()
        .filter_map(|action| match action {
            SidebarAction::OpenChannel { channel_id } => Some(*channel_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(channels, vec![second, first]);
    // Channel rows precede worktrees in the sidebar.
    assert!(matches!(
        cycle.first(),
        Some(SidebarAction::OpenChannel { .. })
    ));
}

#[test]
fn worktree_sort_pins_root_and_uses_creation_evidence_before_stable_import_fallback() {
    let mut entry = project();
    let mut root = worktree(10, "main", false);
    root.path = entry.repository.clone();
    let mut older = worktree(11, "z-old", false);
    older.created_at_unix_ms = Some(100);
    let mut newer = worktree(12, "a-new", false);
    newer.created_at_unix_ms = Some(200);
    let imported = worktree(13, "imported", false);
    entry.worktrees = vec![imported, older, root, newer].into();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = expanded_worktree_state();
    let order = |state: &SidebarState| {
        filtered_projects(&model, state, false)[0]
            .worktrees
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    let id = |id| WorktreeId::from_uuid(Uuid::from_u128(id));
    assert_eq!(order(&state), vec![id(10), id(12), id(11), id(13)]);
    state.set_worktree_sort(crate::settings::WorktreeSort::Oldest);
    assert_eq!(order(&state), vec![id(10), id(11), id(12), id(13)]);
    state.set_worktree_sort(crate::settings::WorktreeSort::Alphabetical);
    assert_eq!(order(&state), vec![id(10), id(12), id(13), id(11)]);
}

/// These run with every read of GitHub and every step of an operation, which
/// nearly always leave every worktree as it was. A repository can have
/// thousands, all of them copied to change one.
#[test]
fn a_pass_that_finds_nothing_new_leaves_the_worktrees_alone() {
    use crate::ui_controls::Holds;
    const NOW: u64 = 1_800_000_000_000;
    let mut entry = display_project();
    let mut awaited = entry.worktrees[1].pull_request().unwrap().clone();
    awaited.needs_review = true;
    entry.worktrees[1].set_pull_request(awaited);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let revision = |model: &SidebarModel| SharedRevisioned::revision(&model.projects[0].worktrees);
    let passes: [(&str, fn(&mut SidebarModel)); 4] = [
        ("review requests", |model| {
            model.projects[0].apply_review_requests(None)
        }),
        ("one read of every pull request", |model| {
            model.projects[0].hold_pull_requests(Holds::at(NOW, Some(1)))
        }),
        ("a read of each", |model| {
            model.projects[0].hold_pull_requests_at(NOW, Some(2), None)
        }),
        ("creation times", |model| {
            model.apply_worktree_creation_times([("/repo/fix-sidebar", 7), ("/elsewhere", 8)])
        }),
    ];
    for (pass, run) in passes {
        let before = revision(&model);
        run(&mut model);
        let changed = revision(&model);
        assert_ne!(changed, before, "{pass}: the first changes a row");
        run(&mut model);
        assert_eq!(revision(&model), changed, "{pass}: the next has none to");
    }
    let row = &model.projects[0].worktrees[1];
    assert!(!row.pull_request().unwrap().needs_review);
    assert_eq!(row.created_at_unix_ms, Some(7));
    model.apply_worktree_creation_times([("/repo/fix-sidebar", 6)]);
    assert_eq!(
        model.projects[0].worktrees[1].created_at_unix_ms,
        Some(7),
        "the latest time stands"
    );

    let before = revision(&model);
    model.projects[0].channels[0].unread = true;
    assert_eq!(revision(&model), before, "nor does a channel's news");
}

#[test]
fn worktree_labels_keep_literal_branches_through_pr_lifecycle() {
    let branch = "Developer/browser-challenge-fix";
    let mut row = worktree(11, branch, false);
    assert_eq!(&*row.chrome.label, branch);
    assert!(row.matches("developer/"));
    assert!(row.matches("challenge"));
    assert!(!row.matches("handling"));
    let mut pr = project().pull_requests.remove(0);
    pr.title = "Fix browser challenge handling".into();
    row.set_pull_request(pr);
    assert_eq!(&*row.chrome.label, branch);
    assert!(row.matches("challenge"));
    assert!(row.matches("handling"));
    assert!(
        row.chrome
            .tooltip
            .contains("Fix browser challenge handling")
    );
    assert!(row.chrome.tooltip.contains(branch));
    row.clear_pull_request();
    assert_eq!(&*row.chrome.label, branch);
    assert!(row.matches("challenge"));
    assert!(!row.matches("handling"));
    assert_eq!(row.branch.as_deref(), Some(branch));
}

#[test]
fn project_filters_restore_native_scroll_without_viewport_messages() {
    use cosmic::iced::{
        Rectangle, Vector,
        advanced::widget::{Operation, operation},
    };

    #[derive(Default)]
    struct Offset(Option<f32>);
    impl Operation for Offset {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            _content_bounds: Rectangle,
            translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&stable_id("projects.scroll")) {
                self.0 = Some(translation.y);
            }
        }
    }

    let renderer = headless_renderer();
    let make = |filter, height| {
        project_scroll(
            cosmic::iced::widget::Space::new()
                .width(200)
                .height(height)
                .into(),
            filter,
            row_interaction::StickyViewport::default(),
        )
    };
    let mut element = make(SidebarFilter::All, 1_000.0);
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(240.0, 200.0));
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::scrollable::scroll_to::<()>(
            stable_id("projects.scroll"),
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(640.0),
            },
        ),
    );

    for (filter, height, expected, scroll_to) in [
        (SidebarFilter::Attention, 500.0, 0.0, Some(170.0)),
        (SidebarFilter::All, 1_000.0, 640.0, None),
        (SidebarFilter::Attention, 500.0, 170.0, None),
        (SidebarFilter::All, 1_000.0, 640.0, None),
        (SidebarFilter::Attention, 0.0, 0.0, None),
        (SidebarFilter::All, 1_000.0, 640.0, None),
    ] {
        element = make(filter, height);
        tree.diff(&mut element);
        node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut offset = Offset::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut offset);
        assert_eq!(offset.0, Some(expected), "{filter:?}");
        if let Some(y) = scroll_to {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &mut operation::scrollable::scroll_to::<()>(
                    stable_id("projects.scroll"),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                ),
            );
        }
    }
}

#[test]
fn attention_forgetting_closed_surface_is_not_read_retention_and_keeps_other_updates() {
    let mut state = SidebarState::default();
    let closed = CardId::new();
    let other = CardId::new();
    let project = project_id(1);
    let worktree = WorktreeId::new();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.observe_agent_update(closed, project, worktree);
    state.observe_card_update(other);
    state.set_agent_activity(
        closed,
        project,
        worktree,
        crate::agent::Activity::new(
            crate::agent::Provider::Codex,
            crate::agent::ActivityState::Waiting,
        ),
    );
    state.forget_card_attention(closed);
    assert!(!state.has_card_update(closed));
    assert!(!state.has_agent_update(project, worktree));
    assert!(state.card_activity(closed).is_none());
    assert!(state.has_card_update(other));
}

#[test]
fn attention_alias_update_transfer_preserves_canonical_owner_without_old_worktree_attribution() {
    let mut state = SidebarState::default();
    let alias = CardId::new();
    let canonical = CardId::new();
    let project = project_id(1);
    let old = WorktreeId::new();
    let current = WorktreeId::new();
    state.observe_agent_update(alias, project, old);
    state.set_update_concerns(BTreeMap::from([(
        alias,
        crate::sidebar::UpdateConcern::Failed,
    )]));
    state.transfer_card_update(alias, canonical);
    assert_eq!(state.card_attention(canonical).failed, 1);
    assert_eq!(state.worktree_attention(project, old).failed, 0);
    assert!(!state.has_card_update(alias));
    assert_eq!(state.agent_updates.get(&canonical), Some(&None));
    assert!(!state.has_agent_update(project, old));
    state.observe_agent_update(canonical, project, current);
    state.observe_agent_update(alias, project, old);
    state.transfer_card_update(alias, canonical);
    assert_eq!(
        state.agent_updates.get(&canonical),
        Some(&Some((project, current)))
    );
    state.transfer_card_update(canonical, canonical);
    assert!(state.has_card_update(canonical));
    assert_eq!(state.worktree_attention(project, current).failed, 1);
    state.forget_card_attention(canonical);
    assert_eq!(
        state.project_attention(project),
        AttentionSummary::default()
    );
}

#[test]
fn channel_attention_keeps_its_project_visible_without_unread_worktrees() {
    let mut entry = project();
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(20));
    entry.channels.push(SidebarChannel::new(
        channel_id,
        "Investigate login".into(),
        true,
        Some(crate::agent::ActivityState::Waiting),
        true,
        2,
        true,
        1,
    ));
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.apply(&SidebarAction::SearchChanged("login".into()));
    let projects = filtered_projects(&model, &state, false);
    assert_eq!(projects.len(), 1);
    assert!(projects[0].worktrees.is_empty());
    assert_eq!(projects[0].channels[0].id, channel_id);
    model.projects[0].channels[0].unread = false;
    assert_eq!(filtered_projects(&model, &state, false).len(), 1);
    assert_eq!(
        model.projects[0].channels[0].activity,
        Some(crate::agent::ActivityState::Waiting),
    );
}

/// Every navigation row laid out in `layout`: its content row's bounds and
/// the bounds of the slots inside it, outermost row first.
///
/// A row is recognised by the grid's own leading icon slot - the only node
/// whose first child is laid out to exactly `ROW_ICON_WIDTH` - so these are
/// the positions the renderer draws at rather than the numbers the builders
/// were handed.
fn navigation_rows(
    layout: Layout<'_>,
    rows: &mut Vec<(cosmic::iced::Rectangle, Vec<cosmic::iced::Rectangle>)>,
) {
    let slots: Vec<cosmic::iced::Rectangle> =
        layout.children().map(|child| child.bounds()).collect();
    if slots
        .first()
        .is_some_and(|slot| (slot.width - ROW_ICON_WIDTH).abs() < 0.5)
    {
        // A child row's label and indicator share one `row_end` in the
        // label's slot: read them out as the label slot and the indicator
        // slot after it, then whatever follows.
        let mut grid = Vec::with_capacity(slots.len() + 1);
        for (index, child) in layout.children().enumerate() {
            let end = (index == 1)
                .then(|| child.children().next())
                .flatten()
                .filter(|end| end.children().count() == 3);
            match end {
                Some(end) => grid.extend(end.children().take(2).map(|part| part.bounds())),
                None => grid.push(child.bounds()),
            }
        }
        rows.push((layout.bounds(), grid));
        return;
    }
    for child in layout.children() {
        navigation_rows(child, rows);
    }
}

fn grid_fixture() -> SidebarModel {
    let mut entry = project();
    // The first worktree is the repository itself, so `main` is the
    // primary row the reported screenshot compares against.
    entry.worktrees[0].path = entry.repository.clone();
    entry.channels.push(SidebarChannel::new(
        ChannelId::from_uuid(Uuid::from_u128(20)),
        "Investigate login".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    ));
    SidebarModel::ready(SidebarMode::Expanded, vec![entry])
}

#[test]
fn long_worktree_labels_cannot_paint_over_status_or_badges() {
    use cosmic::iced::{
        Color, Rectangle,
        advanced::{
            mouse,
            renderer::{Headless, Style},
        },
    };

    let mut row = project().worktrees[1].clone();
    row.chrome.label =
        "feat(claws): add JMR Media and Kari with a very long worktree description".into();
    row.detached = true;
    row.locked = true;
    row.chrome.dirty_badge = Some("3 changed files".into());
    row.chrome.pull_request.as_mut().unwrap().checks = CheckStatus::Passing;

    let frame = |worktree: &SidebarWorktree, query: &str, width: f32| {
        let mut renderer = headless_renderer();
        let mut element = worktree_view(
            &project(),
            worktree,
            true,
            None,
            false,
            GitHubOffer::Absent,
            ProjectMenus::default(),
            WorktreeRowState {
                has_panes: true,
                ..WorktreeRowState::default()
            },
            false,
            None,
            query,
            true,
        );
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(width, WORKTREE_ROW_HEIGHT));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut rows = Vec::new();
        navigation_rows(Layout::new(&node), &mut rows);
        assert_eq!(rows.len(), 1);
        let (bounds, slots) = &rows[0];
        assert!(slots[1].width > 0.0);
        for pair in slots.windows(2) {
            assert!(pair[0].x + pair[0].width <= pair[1].x);
        }
        for slot in slots.iter().skip(2) {
            assert!(slot.x + slot.width <= bounds.x + bounds.width);
        }
        let status_start = slots[2].x.ceil() as usize;
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &cosmic::Theme::dark(),
            &Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let size = Size::new(width as u32, WORKTREE_ROW_HEIGHT as u32);
        (renderer.screenshot(size, 1.0, Color::BLACK), status_start)
    };

    let mut empty = row.clone();
    empty.chrome.label = "".into();
    for width in [220.0, 320.0] {
        let (reference, status_start) = frame(&empty, "", width);
        for query in ["", "claws"] {
            let (painted, actual_start) = frame(&row, query, width);
            assert_eq!(actual_start, status_start);
            let stride = width as usize * 4;
            for y in 0..WORKTREE_ROW_HEIGHT as usize {
                let region = y * stride + status_start * 4..(y + 1) * stride;
                assert_eq!(
                    painted[region.clone()],
                    reference[region],
                    "label ink must stay clear of trailing indicators (width={width}, query={query:?}, y={y})",
                );
            }
        }
    }
}

#[test]
fn navigation_rows_share_one_content_grid() {
    let renderer = headless_renderer();
    let model = grid_fixture();
    let state = SidebarState::default();
    let laid_out = |element: &mut Element<'_, SidebarAction>, width: f32| {
        let mut tree = Tree::new(&*element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 512.0)),
        );
        let mut rows = Vec::new();
        navigation_rows(Layout::new(&node), &mut rows);
        rows
    };
    // `RowInteraction::group` stashes its header's layout for sticky
    // positioning and leaves a childless node in its place, so the header
    // is measured through the builder the group mounts, under the limits
    // the group hands it.
    let header = |compact: bool, width: f32| {
        laid_out(
            &mut project_identity_row(
                &model.projects[0],
                false,
                false,
                compact,
                "",
                ProjectIdentityDetails::default(),
            ),
            width,
        )
    };
    let members = |compact: bool, width: f32| {
        let projects = filtered_projects(&model, &state, compact);
        laid_out(
            &mut project_view(
                &projects[0],
                true,
                compact,
                None,
                false,
                row_interaction::StickyViewport::default(),
            ),
            width,
        )
    };

    let width = design::NAVIGATION_DEFAULT_WIDTH;
    let expanded_header = header(false, width);
    let expanded = members(false, width);
    // The channel, then both worktrees.
    assert_eq!((expanded_header.len(), expanded.len()), (1, 3));
    let (head, channel, primary) = (&expanded_header[0].1, &expanded[0].1, &expanded[1].1);
    assert_eq!(
        (channel[0].x, channel[1].x),
        (head[0].x, head[1].x),
        "project, channel and worktree glyphs and labels share columns",
    );
    assert_eq!(expanded[0].0.x, expanded_header[0].0.x);
    assert_eq!(expanded[0].0.width, expanded_header[0].0.width);
    assert_eq!(
        (channel[0].x, channel[1].x),
        (primary[0].x, primary[1].x),
        "channel and worktree rows share one icon and one label column",
    );
    for (row, slots) in expanded_header.iter().chain(&expanded) {
        assert_eq!(slots[0].height, design::ROW_HEIGHT, "row icon slot height");
        assert_eq!(
            slots[0].center_y(),
            slots[1].center_y(),
            "icon and label sit on one baseline grid",
        );
        assert_eq!(row.height, design::ROW_HEIGHT);
    }

    let compact_header = header(true, rail::CELL_WIDTH);
    let compact = members(true, rail::CELL_WIDTH);
    // Quiet children and creation controls do not fill the compact rail.
    assert_eq!((compact_header.len(), compact.len()), (1, 0));
    for (row, slots) in compact_header.iter().chain(&compact) {
        assert_eq!(slots[0].x, compact_header[0].1[0].x, "one rail column");
        assert_eq!(row.height, design::ROW_HEIGHT);
    }
    for (row, _) in &compact {
        assert_eq!(
            row.x + row.width,
            rail::CELL_WIDTH,
            "every rail row reserves the same indicator slot",
        );
    }
}

#[test]
fn project_drag_label_stays_plain_and_inset_navigation_states_are_rounded() {
    let theme = cosmic::Theme::dark();
    let theme::Button::Custom {
        active,
        hovered,
        pressed,
        ..
    } = row_button_style::<false, false, SIDEBAR_FILL>(false)
    else {
        unreachable!();
    };
    assert!(active(false, &theme).background.is_none());
    assert!(hovered(false, &theme).background.is_none());
    assert!(pressed(false, &theme).background.is_none());
    // Keyboard focus on an unselected row uses the soft neutral focus fill
    // with no accent outline.
    let focused = hovered(true, &theme);
    assert_eq!(
        focused.background,
        Some(cosmic::iced::Background::Color(design::focus_fill(&theme))),
        "keyboard focus fills an unselected row with the neutral focus fill"
    );
    assert_eq!(focused.outline_width, 0.0);
    assert_eq!(
        focused.border_radius,
        theme.cosmic().corner_radii.radius_s.into()
    );
    let theme::Button::Custom {
        active,
        hovered,
        pressed,
        disabled,
    } = row_button_style::<true, false, SIDEBAR_FILL>(true)
    else {
        unreachable!();
    };
    for state in [
        active(false, &theme),
        active(true, &theme),
        hovered(false, &theme),
        hovered(true, &theme),
        pressed(false, &theme),
        pressed(true, &theme),
        disabled(&theme),
    ] {
        assert!(state.background.is_some());
        assert_eq!(
            state.border_radius,
            theme.cosmic().corner_radii.radius_s.into()
        );
    }
}

/// A header that pins sits flush with the top of its scroll area, whose clip
/// takes whatever is drawn outside it.
#[test]
fn a_row_of_a_list_whose_headers_pin_is_ringed_inside_itself() {
    let theme = cosmic::Theme::dark();
    let hc = cosmic::Theme::dark_hc();
    // Selected pinning rows draw a neutral focus edge inside themselves;
    // unselected ones use the neutral focus fill (plus an inner neutral edge
    // in high contrast). Never an outer outline or accent color.
    for (style, selected) in [
        (row_button_style::<false, false, PINNING_FILL>(false), false),
        (pinning_row_style(false), false),
        (pinning_row_style(true), true),
    ] {
        let theme::Button::Custom {
            active,
            hovered,
            pressed,
            ..
        } = style
        else {
            unreachable!();
        };
        for state in [active, hovered, pressed] {
            assert_eq!(state(false, &theme).border_width, 0.0);
            let focused = state(true, &theme);
            assert_eq!(focused.outline_width, 0.0);
            assert!(focused.background.is_some());
            if selected {
                assert!(focused.border_width > 0.0);
                assert_eq!(focused.border_color, design::focus_edge(&theme));
            }
            let hc_focused = state(true, &hc);
            assert_eq!(hc_focused.outline_width, 0.0);
            assert!(hc_focused.border_width > 0.0);
            assert_eq!(hc_focused.border_color, design::focus_edge(&hc));
        }
    }
}

/// The whole point of drawing the header's commands over the row is that
/// they cost the title nothing until they appear. A reservation that is
/// always there is the same as no overlay at all.
#[test]
fn project_hover_commands_preserve_disclosure_position_and_reserve_only_visible_commands() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let model = grid_fixture();
    let width = design::NAVIGATION_DEFAULT_WIDTH;
    let limits = layout::Limits::new(Size::ZERO, Size::new(width, PROJECT_HEADER_HEIGHT));
    let mut element = project_header_row(
        project_identity_row(
            &model.projects[0],
            false,
            false,
            false,
            "",
            ProjectIdentityDetails::default(),
        ),
        vec![
            icon_action(
                Icon::ChannelAdd,
                "New channel",
                None,
                Id::new("test.channel"),
            ),
            icon_action(
                Icon::WorktreeAdd,
                "New worktree",
                None,
                Id::new("test.worktree"),
            ),
        ],
        icon_action(
            Icon::ChevronDown,
            "Collapse",
            None,
            Id::new("test.collapse"),
        ),
    );
    let mut tree = Tree::new(&element);
    let label_edge = |element: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let node = element.as_widget_mut().layout(tree, &renderer, &limits);
        let mut rows = Vec::new();
        navigation_rows(Layout::new(&node), &mut rows);
        assert_eq!(rows.len(), 1, "one header row");
        let label = rows[0].1[1];
        let disclosure = Layout::new(&node).children().last().unwrap().bounds();
        (label.x + label.width, disclosure)
    };

    let resting = label_edge(&mut element, &mut tree);
    let content_edge = width - ICON_CONTROL_SIZE - RowGrid::project(false).gutter();
    assert_eq!(
        resting.0, content_edge,
        "a hidden control reserves nothing: the title runs to the row's own content edge",
    );

    let viewport = Rectangle::with_size(Size::new(width, PROJECT_HEADER_HEIGHT));
    let over = Point::new(width / 2.0, PROJECT_HEADER_HEIGHT / 2.0);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::CursorMoved { position: over }),
        Layout::new(&node),
        mouse::Cursor::Available(over),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut Vec::new()),
        &viewport,
    );
    let hovered = label_edge(&mut element, &mut tree);
    assert_eq!(
        hovered.0,
        content_edge - 2.0 * ICON_CONTROL_SIZE,
        "once the commands are drawn the title stops exactly where they start, so nothing \
             visible runs under them",
    );
    assert_eq!(resting.1, hovered.1, "the disclosure target stays in place");
    assert_eq!(hovered.1.x + hovered.1.width, width);
}

/// Rows with open panes keep a full-strength glyph and idle rows quiet
/// theirs. Channel activity never colors the identity glyph; pull requests
/// retain their meaningful state colors.
#[test]
fn rows_without_panes_quiet_their_glyph_and_channel_glyphs_stay_neutral() {
    use crate::agent::ActivityState;
    assert_eq!(RowInk::of(true, false), RowInk::Full);
    assert_eq!(RowInk::of(false, true), RowInk::Full);
    assert_eq!(RowInk::of(false, false), RowInk::Idle);
    assert!(!RowInk::Full.quiet_glyph());
    assert!(RowInk::Idle.quiet_glyph());
    assert!(RowInk::Muted.quiet_glyph());

    let channel = |activity, unread, has_panes| {
        SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(20)),
            "Investigate login".into(),
            false,
            activity,
            unread,
            0,
            has_panes,
            1,
        )
    };
    let tone = |channel: &SidebarChannel, listing| {
        WorkspaceGlyph::Channel.tone(channel_ink(channel, listing))
    };
    assert_eq!(
        tone(&channel(None, false, true), Listing::Live),
        GlyphTone::Ink(RowInk::Full)
    );
    assert_eq!(
        tone(&channel(None, false, false), Listing::Live),
        GlyphTone::Ink(RowInk::Idle)
    );
    assert_eq!(
        tone(
            &channel(Some(ActivityState::Waiting), false, true),
            Listing::Live
        ),
        GlyphTone::Ink(RowInk::Full),
        "waiting is shown by the indicator, not the glyph"
    );
    assert_eq!(
        tone(
            &channel(Some(ActivityState::Working), false, true),
            Listing::Live
        ),
        GlyphTone::Ink(RowInk::Full),
        "working is shown by the indicator, not the glyph"
    );
    assert_eq!(
        tone(&channel(None, true, false), Listing::Live),
        GlyphTone::Ink(RowInk::Full),
        "unread channels keep neutral identity glyphs"
    );
    assert!(
        channel(None, false, false)
            .accessible_name
            .contains("no open panes")
    );
    assert!(
        !channel(None, false, true)
            .accessible_name
            .contains("no open panes")
    );

    assert_eq!(
        tone(&channel(None, false, true), Listing::Read),
        GlyphTone::Ink(RowInk::Muted),
        "a channel read under Attention recedes though its panes are open"
    );

    assert_eq!(
        worktree_glyph_tone(None, RowInk::of(true, false)),
        GlyphTone::Ink(RowInk::Full)
    );
    assert_eq!(
        worktree_glyph_tone(None, RowInk::of(false, false)),
        GlyphTone::Ink(RowInk::Idle)
    );
    assert_eq!(
        worktree_glyph_tone(None, RowInk::of(false, true)),
        GlyphTone::Ink(RowInk::Full),
        "an unread update keeps a paneless worktree at full strength"
    );
    assert_eq!(
        worktree_glyph_tone(None, RowInk::of(true, false).listed(Listing::Read)),
        GlyphTone::Ink(RowInk::Muted),
        "a worktree read under Attention recedes though its panes are open"
    );
    assert_eq!(
        worktree_glyph_tone(Some(PullRequestTone::Neutral), RowInk::of(false, false)),
        GlyphTone::Ink(RowInk::Idle),
        "a neutral pull request carries no news"
    );
    assert_eq!(
        worktree_glyph_tone(Some(PullRequestTone::Draft), RowInk::of(true, false)),
        GlyphTone::PullRequest(PullRequestTone::Draft),
        "a draft stays quiet on a row with work open"
    );
    let theme = cosmic::Theme::dark();
    assert_eq!(
        GlyphTone::PullRequest(PullRequestTone::Draft).color(&theme),
        GlyphTone::Ink(RowInk::Idle).color(&theme),
        "a draft's glyph is as quiet as an idle row's, its shape telling it apart"
    );
    for tone in [
        PullRequestTone::Draft,
        PullRequestTone::Merged,
        PullRequestTone::Danger,
    ] {
        assert_eq!(
            worktree_glyph_tone(Some(tone), RowInk::of(false, false)),
            GlyphTone::PullRequest(tone)
        );
    }
}

/// An idle row, with nothing open and nothing new, paints its name as
/// strongly as a row with work open: in a long-lived workspace most rows are
/// idle, and greying all their names made ordinary content read as disabled.
/// Only a row receding as a whole, here one read under Attention, paints its
/// name in another ink. Checked on the drawn pixels in both themes.
#[test]
fn idle_rows_keep_full_strength_names() {
    use cosmic::iced::{
        Color, Rectangle,
        advanced::{
            mouse,
            renderer::{Headless, Style},
        },
    };
    const TITLE: &str = "Investigate login";
    const WIDTH: f32 = 260.0;
    let row = |has_panes, listing| {
        let channel = SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(21)),
            TITLE.into(),
            false,
            None,
            false,
            1,
            has_panes,
            1,
        );
        channel_view(
            &project(),
            &channel,
            listing,
            channel.attention,
            false,
            false,
            None,
            "",
            ChannelOffers::default(),
        )
    };
    // How much ink the name lays down: its pixels' departure from the
    // ground, summed over its bounds.
    let name_ink = |theme: &cosmic::Theme, has_panes, listing| {
        let bounds = drawn_texts(row(has_panes, listing), WIDTH)
            .into_iter()
            .find(|(text, _)| text == TITLE)
            .expect("the row draws its name")
            .1;
        let mut renderer = headless_renderer();
        let mut element = row(has_panes, listing);
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(WIDTH, WORKTREE_ROW_HEIGHT));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        element.as_widget().draw(
            &tree,
            &mut renderer,
            theme,
            &Style {
                // What the sidebar's container passes down to unstyled text.
                text_color: theme.current_container().on.into(),
                ..Style::default()
            },
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        let ground: Color = theme.current_container().base.into();
        let ground = ground.into_rgba8();
        let width = WIDTH as usize;
        let pixels = renderer.screenshot(
            Size::new(width as u32, WORKTREE_ROW_HEIGHT as u32),
            1.0,
            Color::from_rgba8(ground[0], ground[1], ground[2], 1.0),
        );
        let (left, right) = (bounds.x as usize, (bounds.x + bounds.width) as usize);
        let (top, bottom) = (bounds.y as usize, (bounds.y + bounds.height) as usize);
        (top..bottom.min(WORKTREE_ROW_HEIGHT as usize))
            .flat_map(|y| (left..right.min(width)).map(move |x| (y * width + x) * 4))
            .map(|offset| {
                pixels[offset..offset + 3]
                    .iter()
                    .zip(ground)
                    .map(|(value, ground)| value.abs_diff(ground))
                    .max()
                    .unwrap_or(0)
            })
            .map(u32::from)
            .sum::<u32>()
    };
    for (label, theme) in [
        ("light", cosmic::Theme::light()),
        ("dark", cosmic::Theme::dark()),
    ] {
        let open = name_ink(&theme, true, Listing::Live);
        let idle = name_ink(&theme, false, Listing::Live);
        let read = name_ink(&theme, true, Listing::Read);
        assert!(open > 1_000, "{label}: the name is drawn at all ({open})");
        assert!(
            idle.abs_diff(open) <= open / 100,
            "{label}: an idle row's name keeps full strength (open {open}, idle {idle})"
        );
        // The measure can tell the two inks apart: a row read under
        // Attention, which does recede, draws its name differently.
        assert!(
            read.abs_diff(open) > open / 100,
            "{label}: a row read under Attention recedes (open {open}, read {read})"
        );
    }
}

#[test]
fn worktree_pane_occupancy_is_keyed_by_project_and_worktree() {
    let project = ProjectId::from_uuid(Uuid::from_u128(1));
    let other_project = ProjectId::from_uuid(Uuid::from_u128(2));
    let worktree = WorktreeId::from_uuid(Uuid::from_u128(3));
    let other = WorktreeId::from_uuid(Uuid::from_u128(4));
    let mut state = SidebarState::default();
    assert!(!state.worktree_has_panes(project, worktree));

    state.set_worktrees_with_panes(BTreeSet::from([(project, worktree)]));
    assert!(state.worktree_has_panes(project, worktree));
    assert!(!state.worktree_has_panes(project, other));
    assert!(!state.worktree_has_panes(other_project, worktree));

    state.set_worktrees_with_panes(BTreeSet::new());
    assert!(!state.worktree_has_panes(project, worktree));
}

#[test]
fn a_paneless_worktree_says_so_to_assistive_technology() {
    let row = worktree(1, "feature", false);
    assert!(
        worktree_accessible_name(&row, false, false, &WorktreeRowState::default())
            .ends_with(", no open panes")
    );
    let with_panes = WorktreeRowState {
        has_panes: true,
        ..WorktreeRowState::default()
    };
    assert!(!worktree_accessible_name(&row, false, false, &with_panes).contains("no open panes"));
}

/// A worktree row's name counts every agent in it by what it is doing, in
/// the words its mark's tooltip says (#7954): three at work are not "agent
/// working", one waiting doesn't hide the others still working, and unread
/// news is said once.
#[test]
fn a_worktree_name_counts_each_agent_by_what_it_is_doing() {
    let row = worktree(1, "feature", false);
    let named = |attention: AttentionSummary| {
        let state = WorktreeRowState {
            attention,
            unread: attention.unread != 0,
            activity: attention.activity(),
            has_panes: true,
            ..WorktreeRowState::default()
        };
        let name = worktree_accessible_name(&row, false, false, &state).into_owned();
        assert_eq!(
            name.strip_prefix(&*row.chrome.accessible_name),
            Some(format!(", {}", attention.description()).as_str()),
            "{name}"
        );
        name
    };
    assert!(
        named(AttentionSummary {
            working: 3,
            ..AttentionSummary::default()
        })
        .ends_with(", 3 agents working")
    );
    assert!(
        named(AttentionSummary {
            working: 2,
            waiting: 1,
            question: 1,
            ..AttentionSummary::default()
        })
        .ends_with(", 1 agent waiting for your answer, 2 agents working")
    );
    let news = named(AttentionSummary {
        working: 1,
        unread: 1,
        ..AttentionSummary::default()
    });
    assert!(news.ends_with(", 1 agent working, 1 unread chat"), "{news}");
    assert!(!news.contains("unread agent update"), "{news}");
}

/// A row with no indicator keeps no room for one, so its label reaches the
/// row's end. An indicator ends the label sooner but moves nothing: the
/// label starts where it did, and every one-column indicator ends the
/// label at the same place.
#[test]
fn row_indicators_end_the_label_without_moving_it() {
    let renderer = headless_renderer();
    let channel = |activity, unread, chats| {
        SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(20)),
            "Investigate login".into(),
            false,
            activity,
            unread,
            chats,
            chats > 0,
            1,
        )
    };
    let label_slot = |channel: &SidebarChannel| {
        let mut element = channel_view(
            &project(),
            channel,
            Listing::Live,
            channel.attention,
            false,
            false,
            Some(1),
            "",
            ChannelOffers::default(),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(
                Size::ZERO,
                Size::new(design::NAVIGATION_DEFAULT_WIDTH, design::ROW_HEIGHT),
            ),
        );
        let mut rows = Vec::new();
        navigation_rows(Layout::new(&node), &mut rows);
        assert_eq!(rows.len(), 1);
        rows[0].1[1]
    };
    let plain = label_slot(&channel(None, false, 1));
    for (state, row) in [
        (
            "a working spinner",
            channel(Some(crate::agent::ActivityState::Working), false, 1),
        ),
        ("an attention badge", channel(None, true, 1)),
        ("a chat count", channel(None, false, 4)),
    ] {
        let slot = label_slot(&row);
        assert_eq!(slot.x, plain.x, "{state} moved the label");
        assert_eq!(
            slot.width,
            plain.width - ROW_STATUS_WIDTH - ROW_GUTTER,
            "{state} ends the label a gutter before its column",
        );
    }
    let content_end = design::NAVIGATION_DEFAULT_WIDTH - ROW_GUTTER;
    assert_eq!(
        plain.x + plain.width,
        content_end,
        "an idle row's label runs to its end"
    );
}

/// A status is one mark in its slot, whatever the row has to say: the most
/// pressing state's, with no word beside it. Its tooltip says the rest.
#[test]
fn a_status_is_one_mark_and_no_words() {
    let renderer = headless_renderer();
    let failed = |failure| AttentionSummary::default().failing(Some(failure));
    let working = AttentionSummary {
        working: 1,
        ..AttentionSummary::default()
    };
    let waiting = AttentionSummary {
        waiting: 1,
        ..AttentionSummary::default()
    };
    let cases = [
        ("unread", AttentionSummary::default()),
        ("working", working),
        ("waiting", waiting),
        ("failed", failed(Failure::Failed)),
        ("crashed", failed(Failure::Crashed)),
        ("cut off", failed(Failure::CutOff)),
        (
            "waiting beside a failure",
            waiting.failing(Some(Failure::Crashed)),
        ),
    ];
    for (name, mut summary) in cases {
        for unread in [1, 120] {
            summary.unread = unread;
            let status: RowStatus<SidebarAction> =
                attention_status(summary, StatusTooltip::Mark).expect(name);
            assert_eq!(status.width_bound, ROW_STATUS_WIDTH, "{name}");
            let mut element = status.element;
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(200.0, WORKTREE_ROW_HEIGHT)),
            );
            let mut collect = TextsAndControls::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
            assert!(collect.texts.is_empty(), "{name}: {:?}", collect.texts);
            assert_eq!(node.bounds().width, ROW_STATUS_WIDTH, "{name}");
        }
    }
}

/// A checkout's row ends in one mark however much there is to say of it, the
/// most pressing first: an agent waiting for the person, a deletion that
/// failed, the agents' own states, then the branch's review and checks, then
/// what is only so.
#[test]
fn a_worktree_row_ends_in_its_most_pressing_mark() {
    let renderer = headless_renderer();
    let mut worktree = worktree(3, "feature", false);
    worktree.locked = true;
    let mut pr = project().pull_requests.remove(0);
    pr.state = Some(WorktreePullRequestState::Open);
    pr.needs_review = true;
    worktree.set_pull_request(pr);
    let failed_deletion = || {
        Some(RowDeletion::Failed {
            reason: "busy".into(),
            can_keep: true,
            review: false,
        })
    };
    let end = |worktree: &SidebarWorktree, attention: AttentionSummary| {
        let row_state = WorktreeRowState {
            attention,
            ..WorktreeRowState::default()
        };
        let mut element = worktree_view(
            &project(),
            worktree,
            true,
            None,
            false,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            row_state,
            false,
            Some(1),
            "",
            true,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, WORKTREE_ROW_HEIGHT)),
        );
        let mut collect = TextsAndControls::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut collect);
        assert_eq!(collect.texts.len(), 1, "{:?}", collect.texts);
        let title = collect.texts[0].1;
        300.0 - ROW_GUTTER - (title.x + title.width)
    };
    // However many facts and states hold, the title ends one slot and its
    // gutter before the row's end.
    let one = ROW_STATUS_WIDTH + ROW_GUTTER;
    let states = [
        AttentionSummary::default(),
        AttentionSummary {
            waiting: 1,
            unread: 3,
            ..AttentionSummary::default()
        }
        .failing(Some(Failure::Crashed)),
    ];
    for deletion in [None, failed_deletion(), Some(RowDeletion::Deleting)] {
        worktree.deletion = deletion;
        for attention in states {
            let taken = end(&worktree, attention);
            assert!(
                (taken - one).abs() < 0.5,
                "{:?}, {attention:?}: {taken}px",
                worktree.deletion
            );
        }
    }
}

/// What an agent left running can go on for days, so a branch held up by a
/// review or a failed check shows that instead; news of an agent does not
/// give way. Only a branch's marks have a tooltip of their own.
#[test]
fn a_held_up_branch_outranks_what_an_agent_left_running() {
    let mut worktree = worktree(3, "feature", false);
    let mut pr = project().pull_requests.remove(0);
    pr.state = Some(WorktreePullRequestState::Open);
    pr.needs_review = true;
    worktree.set_pull_request(pr);
    let of_branch = |worktree: &SidebarWorktree, attention| {
        let row_state = WorktreeRowState {
            attention,
            ..WorktreeRowState::default()
        };
        let status = worktree_status(worktree, &row_state, true, false, true).expect("a mark");
        crate::interaction::has_tooltip(&Tree::new(&status.element))
    };
    let background = AttentionSummary {
        background: 1,
        ..AttentionSummary::default()
    };
    let unread = AttentionSummary {
        unread: 1,
        ..AttentionSummary::default()
    };
    assert!(of_branch(&worktree, background));
    assert!(!of_branch(&worktree, unread));
    let plain = self::worktree(3, "feature", false);
    assert!(!of_branch(&plain, background));
}

/// Failing checks are for the person to act on, so they take the place of the
/// mark that says only that something may not be finished, whether a stopped
/// chat left it or a run ended without saying how. A requested review does
/// not, nor do failing checks take the place of any other news.
#[test]
fn failing_checks_outrank_what_may_not_be_finished() {
    let with_checks = |checks, needs_review| {
        let mut worktree = worktree(3, "feature", false);
        let mut pr = project().pull_requests.remove(0);
        pr.state = Some(WorktreePullRequestState::Open);
        pr.checks = checks;
        pr.needs_review = needs_review;
        worktree.set_pull_request(pr);
        worktree
    };
    // Only a branch's marks have a tooltip of their own.
    let of_branch = |worktree: &SidebarWorktree, row_state: &WorktreeRowState| {
        let status = worktree_status(worktree, row_state, true, false, true).expect("a mark");
        crate::interaction::has_tooltip(&Tree::new(&status.element))
    };
    let failing = with_checks(CheckStatus::Failing, false);
    let review = with_checks(CheckStatus::Passing, true);
    let unknown = AttentionSummary::card(None, true, Some(UpdateConcern::Unconfirmed));
    let quiet = AttentionSummary::default();
    let unread = AttentionSummary { unread: 1, ..quiet };
    let left = || left_words("console disconnected", None);
    for (attention, unfinished) in [(unknown, None), (quiet, left()), (unread, left())] {
        let state = WorktreeRowState {
            attention,
            unfinished,
            ..WorktreeRowState::default()
        };
        assert!(of_branch(&failing, &state), "{state:?}");
        assert!(!of_branch(&review, &state), "{state:?}");
    }
    let working = AttentionSummary {
        working: 1,
        ..quiet
    };
    let failed = quiet.failing(Some(crate::agent::standing::Failure::Failed));
    for attention in [unread, working, failed] {
        let state = WorktreeRowState {
            attention,
            ..WorktreeRowState::default()
        };
        assert!(!of_branch(&failing, &state), "{attention:?}");
    }
}

/// A row being deleted ends in the deletion's mark, so only its tooltip can
/// say what goes on in the sessions that end with it.
#[test]
fn a_worktree_being_deleted_still_tells_its_sessions_news() {
    let mut row = worktree(1, "feature", false);
    let state = WorktreeRowState {
        attention: AttentionSummary {
            working: 2,
            ..AttentionSummary::default()
        },
        unfinished: left_words("console disconnected", None),
        background: Some("Waiting for a background command: cargo build".into()),
        ..WorktreeRowState::default()
    };
    let news = "2 agents working\nConsole disconnected\n\
                Waiting for a background command: cargo build";
    let kept = worktree_tooltip(&row, false, None, &state);
    assert!(kept.ends_with(news), "{kept}");
    row.deletion = Some(RowDeletion::Deleting);
    assert_eq!(
        project_list::deletion_tooltip(
            &worktree_tooltip(&row, false, None, &state),
            row.deletion.as_ref()
        )
        .plain(),
        format!("{kept}\nDeleting…")
    );
}

#[test]
fn a_row_words_how_long_ago_its_chats_were_active() {
    let now = 1_790_000_000_000;
    let calendar = crate::ui_controls::Calendar::at_unix_ms(now);
    assert_eq!(
        project_list::last_active_line(now - 5 * 60_000, &calendar).unwrap(),
        "Last active 5 min ago"
    );
}

#[test]
fn the_main_checkouts_name_says_what_it_is() {
    let row = worktree(1, "feature", false);
    let state = WorktreeRowState::default();
    assert!(worktree_accessible_name(&row, true, false, &state).contains("Main checkout"));
    assert!(!worktree_accessible_name(&row, false, false, &state).contains("Main checkout"));
}

/// Fading the end off names that share a start leaves them reading the same,
/// so those fade their start; a name that is told apart sooner fades as usual.
#[test]
fn only_names_a_narrow_list_would_show_alike_keep_their_end() {
    let named = |number, name: &str| {
        let mut project = project();
        project.id = project_id(number);
        project.name = name.into();
        project
    };
    let projects = vec![
        named(1, "northwind-platform-dashboard"),
        named(2, "harbor"),
        named(3, "northwind-platform-documents"),
        named(4, "a-lighthouse-keepers-long-log"),
    ];
    let alike = names_alike_at_the_start(&projects, 240.0);
    assert_eq!(alike, BTreeSet::from([project_id(1), project_id(3)]));
    assert!(
        names_alike_at_the_start(&projects, 420.0).is_empty(),
        "each fits whole"
    );
    let same = vec![
        named(1, "northwind-platform-dashboard"),
        named(2, "northwind-platform-dashboard"),
    ];
    assert!(
        names_alike_at_the_start(&same, 240.0).is_empty(),
        "no part of the name tells these apart"
    );
}

#[test]
fn attention_mark_keeps_its_tooltip_only_when_the_row_does_not_describe_it() {
    for unread in [0, 2] {
        let summary = AttentionSummary {
            unread,
            waiting: 1,
            approval: 1,
            ..AttentionSummary::default()
        };
        let status = channel_status(summary, None, 1, None).expect("channel has an attention mark");
        assert!(!crate::interaction::has_tooltip(&Tree::new(
            &status.element
        )));

        let standalone = attention_indicator::<SidebarAction>(summary).expect("attention mark");
        assert!(crate::interaction::has_tooltip(&Tree::new(&standalone)));
    }
}

/// A channel whose idle chat the provider will run again by itself says so
/// in its tooltip and accessible name, and shows the muted loop mark in
/// place of its chat count (#7368); any attention state outranks the mark.
#[test]
fn a_scheduled_channel_shows_its_loop_mark_below_attention() {
    let scheduled = "Every 10 minutes · next 3:40 PM";
    let row = |unread: usize| {
        let mut channel = SidebarChannel::new(
            ChannelId::new(),
            "Watch CI".into(),
            false,
            None,
            unread > 0,
            3,
            true,
            0,
        )
        .with_scheduled(Some(scheduled.into()));
        channel.attention.unread = unread;
        channel
    };
    let quiet = row(0);
    assert_eq!(
        quiet.tooltip_for_test(),
        format!("Watch CI · 3 chats\nScheduled: {scheduled}")
    );
    assert!(
        quiet
            .accessible_name_for_test()
            .ends_with(&format!(", Scheduled: {scheduled}")),
        "{}",
        quiet.accessible_name_for_test()
    );
    let status = channel_status(quiet.attention, None, quiet.chats, Some(scheduled))
        .expect("a scheduled channel shows its mark");
    assert_eq!(status.width_bound, ROW_STATUS_WIDTH);
    assert!(!crate::interaction::has_tooltip(&Tree::new(
        &status.element
    )));
    assert!(
        channel_row_layout(&quiet, 280.0, false).badge().is_none(),
        "the loop mark takes the count's place"
    );
    let news = row(120);
    assert!(
        channel_row_layout(&news, 280.0, false).badge().is_none(),
        "unread news is a mark, never a number"
    );
    assert!(
        !SidebarChannel::new(
            ChannelId::new(),
            "Watch CI".into(),
            false,
            None,
            false,
            3,
            true,
            0,
        )
        .tooltip_for_test()
        .contains("Scheduled")
    );
}

/// A worktree or checkout row whose idle chat the provider will run again by
/// itself shows the channel row's loop mark, below every attention state, and
/// says so in its accessible name (#7469). So does the rail, in the corner
/// its working spinner takes.
#[test]
fn a_scheduled_worktree_shows_its_loop_mark_below_attention() {
    let scheduled = "Every 10 minutes · next 3:40 PM";
    let row = worktree(1, "feature", false);
    let quiet = WorktreeRowState {
        has_panes: true,
        scheduled: Some(scheduled.into()),
        ..WorktreeRowState::default()
    };
    assert!(
        worktree_accessible_name(&row, false, false, &quiet)
            .ends_with(&format!(", Scheduled: {scheduled}")),
        "{}",
        worktree_accessible_name(&row, false, false, &quiet)
    );
    let status = worktree_status(&row, &quiet, false, false, true)
        .expect("a scheduled worktree shows its mark");
    assert_eq!(status.width_bound, ROW_STATUS_WIDTH);
    assert!(!crate::interaction::has_tooltip(&Tree::new(
        &status.element
    )));
    assert!(worktree_status(&row, &WorktreeRowState::default(), false, false, true).is_none());

    assert_eq!(
        worktree_indicator(&quiet),
        Some(WorktreeIndicator::Scheduled)
    );
    let states: [(&str, fn(&mut AttentionSummary)); 7] = [
        ("unread", |summary| summary.unread = 120),
        ("working", |summary| summary.working = 1),
        ("waiting", |summary| summary.waiting = 1),
        ("approval", |summary| {
            summary.waiting = 1;
            summary.approval = 1;
        }),
        ("question", |summary| {
            summary.waiting = 1;
            summary.question = 1;
        }),
        ("failed", |summary| summary.failed = 1),
        ("limited", |summary| summary.limited = 1),
    ];
    for (state, set) in states {
        let mut news = quiet.clone();
        set(&mut news.attention);
        let status = worktree_status(&row, &news, false, false, true)
            .expect("worktree attention has a mark");
        assert!(
            !crate::interaction::has_tooltip(&Tree::new(&status.element)),
            "the row's own tooltip says {state}"
        );
        assert!(
            worktree_accessible_name(&row, false, false, &news)
                .contains(&news.attention.description())
        );
        assert_eq!(
            worktree_indicator(&news),
            Some(WorktreeIndicator::Attention(news.attention)),
            "{state} outranks the loop mark"
        );
        assert_eq!(
            rail::Badges::attention(news.attention).scheduled(true),
            rail::Badges::attention(news.attention),
            "{state} outranks the loop mark in the rail"
        );
    }
    // The row's own agent, before its attention is counted, outranks it too.
    let waiting = WorktreeRowState {
        activity: Some(crate::agent::ActivityState::Waiting),
        ..quiet.clone()
    };
    assert!(matches!(
        worktree_indicator(&waiting),
        Some(WorktreeIndicator::Attention(_))
    ));

    assert_eq!(
        rail::Badges::default().scheduled(true).activity,
        Some(rail::Activity::Scheduled)
    );
    assert_eq!(rail::Badges::default().scheduled(false).activity, None);
    assert_eq!(
        rail_deletion_badges(
            Some(&RowDeletion::Deleting),
            AttentionSummary::default(),
            true
        ),
        rail::Badges::busy(),
        "a row on its way out says only that"
    );
    assert_eq!(
        rail_deletion_badges(
            Some(&RowDeletion::Failed {
                reason: "busy".into(),
                can_keep: false,
                review: false,
            }),
            AttentionSummary::default(),
            true
        ),
        rail::Badges::warning(),
    );
}

/// A chat count wider than the slot widens it towards the title rather than
/// being drawn over it, and stays under the delete control's fill.
#[test]
fn a_wide_chat_count_gives_way_to_its_title_and_hides_under_delete() {
    let channel = SidebarChannel::new(
        ChannelId::new(),
        "Investigate why switching channels stalls".into(),
        false,
        None,
        false,
        120,
        true,
        1,
    );
    let cover = end_controls_width(
        1,
        channel_status(channel.attention, None, channel.chats, None)
            .expect("the channel counts its chats")
            .width_bound,
    );
    for width in (160..=360).step_by(20) {
        let width = width as f32;
        let row = channel_row_layout(&channel, width, false);
        let (count, badge) = row.badge().expect("the row counts its chats");
        assert_eq!(count, "99+");
        assert!(
            row.title.x + row.title.width <= badge.x,
            "at {width}px the title {:?} runs under the count {badge:?}",
            row.title
        );
        assert!(
            badge.x >= width - cover,
            "at {width}px the count {badge:?} peeks past the delete fill, {cover}px wide"
        );
    }
}

/// The controls over a row's end are opaque across all of them, and across a
/// status wider than they are.
#[test]
fn end_controls_cover_themselves_and_the_status() {
    assert_eq!(end_controls_width(1, ROW_STATUS_WIDTH), {
        ICON_CONTROL_SIZE.max(ROW_GUTTER + ROW_STATUS_WIDTH).ceil()
    });
    assert!(end_controls_width(2, ROW_STATUS_WIDTH) >= 2.0 * ICON_CONTROL_SIZE);
    assert!(end_controls_width(1, 90.0) >= ROW_GUTTER + 90.0);
}

/// How far right anything inside the scroll viewport's padded content
/// reaches. The `filtered_scroll` decorator, the scrollable and its content
/// container all span the pane deliberately; the first node inside that
/// container's padding is at depth three.
fn content_right_edge(layout: Layout<'_>, depth: usize) -> f32 {
    let own = if depth >= 3 {
        layout.bounds().x + layout.bounds().width
    } else {
        f32::MIN
    };
    layout.children().fold(own, |edge, child| {
        edge.max(content_right_edge(child, depth + 1))
    })
}

#[test]
fn sidebar_content_clears_the_scrollbar_rail_inside_the_viewport() {
    let renderer = headless_renderer();
    let model = grid_fixture();
    let state = SidebarState::default();
    for (compact, width) in [
        (false, design::NAVIGATION_DEFAULT_WIDTH),
        (false, EXPANDED_WIDTH_MIN),
        // A fractional logical width is what a 1.25 display scale hands a
        // pane whose device width is odd.
        (false, 259.5),
        (true, COMPACT_WIDTH),
    ] {
        let mut element = project_list(&model, &state, compact, false);
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 240.0)),
        );
        assert_eq!(
            Layout::new(&node).bounds().width,
            width,
            "the scrollable still spans the pane: the rail is inset inside \
                 its viewport rather than taken off a container around it",
        );
        let edge = content_right_edge(Layout::new(&node), 0);
        assert!(
            edge <= width - design::SCROLLBAR_GUTTER,
            "content reaches {edge} of {width}, under the rail",
        );
        assert!(
            edge > width - 2.0 * design::SCROLLBAR_GUTTER,
            "content stops {} short of {width}: more than the rail, so the \
                 reservation is not what is holding it back",
            width - edge,
        );
    }
}

/// A filter is saved with the window, so the field says how to be rid of it.
/// Behind a dialog it takes no press, like the field itself.
#[test]
fn a_file_filter_with_text_can_be_cleared_in_its_field() {
    use crate::ui_controls::accessibility_probe::press_field_end;
    let model = panel_model();
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::ToggleFilesFilter { key: main_key() });
    let press = |state: &SidebarState, modal_open: bool| {
        press_field_end(
            || files_inspector_panel(&model, state, modal_open).body,
            "Filter files",
        )
    };
    assert!(press(&state, false).is_empty(), "there is nothing to clear");

    state.apply(&SidebarAction::FilesQueryChanged {
        key: main_key(),
        query: "app".into(),
    });
    assert!(press(&state, true).is_empty());
    let pressed = press(&state, false);
    let [clear] = pressed.as_slice() else {
        panic!("{pressed:?}")
    };
    state.apply(clear);
    assert_eq!(state.files_query(), "");
    assert!(state.files_filter_open(), "the field stays to type in");
}

#[test]
fn hiding_file_filter_does_not_leave_an_invisible_query() {
    let mut state = SidebarState::default();
    let key = main_key();
    state.apply(&SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "missing".into(),
    });
    state.apply(&SidebarAction::ToggleFilesFilter { key });
    assert!(!state.files_filter_open());
    assert_eq!(state.files_query(), "");
}

#[test]
fn unread_attention_is_owned_and_acknowledged_per_pane() {
    let mut state = SidebarState::default();
    let project = project_id(1);
    let worktree = WorktreeId::from_uuid(Uuid::from_u128(2));
    let first = CardId::from_uuid(Uuid::from_u128(4));
    let second = CardId::from_uuid(Uuid::from_u128(5));
    state.observe_agent_update(first, project, worktree);
    state.observe_agent_update(second, project, worktree);
    state.acknowledge_agent_update(first, &AttentionPlacement::default());
    assert!(!state.has_card_update(first));
    assert!(state.has_card_update(second));
    assert!(state.has_agent_update(project, worktree));
    state.clear_agent_activity(second);
    assert!(
        state.has_agent_update(project, worktree),
        "provider exit is not acknowledgement"
    );
    state.acknowledge_agent_update(second, &AttentionPlacement::default());
    assert!(!state.has_agent_update(project, worktree));
    state.observe_card_update(first);
    assert!(state.has_card_update(first));
    assert!(!state.has_agent_update(project, worktree));
    state.observe_agent_update(first, project, worktree);
    assert!(state.has_agent_update(project, worktree));
    let other = WorktreeId::from_uuid(Uuid::from_u128(3));
    state.observe_agent_update(first, project, other);
    assert!(
        !state.has_agent_update(project, worktree),
        "reattribution cannot leave stale worktree attention"
    );
    assert!(state.has_agent_update(project, other));
}

#[test]
fn working_agents_aggregate_without_clearing_other_agents_or_unread_updates() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut state = SidebarState::default();
    let project = project_id(1);
    let worktree = WorktreeId::from_uuid(Uuid::from_u128(2));
    let other = WorktreeId::from_uuid(Uuid::from_u128(3));
    let first = CardId::from_uuid(Uuid::from_u128(4));
    let second = CardId::from_uuid(Uuid::from_u128(5));
    let activity = |state| Activity::new(Provider::Omp, state);
    state.observe_agent_update(first, project, worktree);
    state.set_agent_activity(first, project, worktree, activity(ActivityState::Working));
    state.set_agent_activity(second, project, worktree, activity(ActivityState::Waiting));
    assert_eq!(
        state.agent_activity(project, worktree),
        Some(ActivityState::Waiting)
    );
    assert_eq!(
        state.card_activity(first).unwrap().state,
        ActivityState::Working
    );
    assert_eq!(state.agent_activity(project, other), None);
    state.set_agent_activity(first, project, worktree, activity(ActivityState::Idle));
    assert_eq!(
        state.agent_activity(project, worktree),
        Some(ActivityState::Waiting)
    );
    state.set_agent_activity(second, project, other, activity(ActivityState::Working));
    assert_eq!(state.agent_activity(project, worktree), None);
    assert_eq!(
        state.agent_activity(project, other),
        Some(ActivityState::Working)
    );
    state.clear_agent_activity(second);
    assert_eq!(state.agent_activity(project, other), None);
    assert!(state.has_agent_update(project, worktree));
}

#[test]
fn standalone_activity_and_reattribution_keep_attention_on_its_pane() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut state = SidebarState::default();
    let card = CardId::from_uuid(Uuid::from_u128(4));
    let project = project_id(1);
    let worktree = WorktreeId::from_uuid(Uuid::from_u128(2));
    let working = Activity::new(Provider::Omp, ActivityState::Working);
    state.set_card_activity(card, working);
    assert_eq!(state.card_activity(card), Some(working));
    assert_eq!(state.agent_activity(project, worktree), None);
    assert!(
        !state.has_card_update(card),
        "activity is not unread attention"
    );
    state.observe_card_update(card);
    state.set_agent_activity(card, project, worktree, working);
    assert!(state.has_agent_update(project, worktree));
    state.set_card_activity(card, working);
    assert!(state.has_card_update(card));
    assert!(!state.has_agent_update(project, worktree));
    assert_eq!(state.agent_activity(project, worktree), None);
    state.clear_agent_activity(card);
    assert_eq!(state.card_activity(card), None);
    assert!(state.has_card_update(card));
}

#[test]
fn group_mutations_cover_folded_files_and_preserve_rename_halves() {
    let mut snapshot = snapshot();
    let mut renamed = changed(
        repo_path("keep.rs"),
        ChangeArea::Unstaged,
        ChangeKind::Renamed,
        None,
    );
    renamed.old_path = Some(repo_path("old.rs"));
    snapshot.status.entries = vec![
        changed(
            repo_path("src/hidden.rs"),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        ),
        renamed.clone(),
        changed(
            repo_path("keep.rs"),
            ChangeArea::Staged,
            ChangeKind::Modified,
            None,
        ),
    ];
    let source = SourceControlModel::ready(main_key(), &snapshot);
    let group = source.group(ChangeArea::Unstaged).unwrap();
    let stage = group_commands(&source, group, false)
        .into_iter()
        .filter_map(|command| command.action)
        .find_map(|action| {
            match resolve_group_command(&SidebarState::default(), &source, &action) {
                Some(SidebarAction::Stage { selection, .. }) => Some(selection),
                _ => None,
            }
        })
        .unwrap();
    assert_eq!(stage.len(), 2);
    assert!(stage.contains(&PathSelection::from_changed_path(&renamed)));
    assert!(
        stage
            .iter()
            .any(|selection| selection.path == repo_path("src/hidden.rs"))
    );
}

#[test]
fn the_panel_offers_cancel_and_the_whole_of_gits_output() {
    let renderer = headless_renderer();
    let mut source = SourceControlModel::ready(main_key(), &snapshot());
    let mut state = panel_state(&panel_model());
    let shows = |source: &SourceControlModel, state: &SidebarState| {
        let mut model = panel_model();
        model.source_control = Some(source.clone());
        (
            accessible_names(&renderer, git_panel(&model, state, 380.0, false)),
            frame_enter_presses(&renderer, git_panel(&model, state, 380.0, false)),
        )
    };
    let cancels = |actions: &[SidebarAction]| {
        actions
            .iter()
            .any(|action| matches!(action, SidebarAction::CancelMutation { .. }))
    };

    source.set_mutation(Some(MutationKind::Commit));
    assert!(!cancels(&shows(&source, &state).1), "most end at once");
    source.set_mutation_wait(MutationWait::Long { cancellable: true });
    let (names, actions) = shows(&source, &state);
    assert!(
        names.iter().any(|name| name == "Cancel the commit"),
        "{names:?}"
    );
    assert!(cancels(&actions));
    source.set_mutation_wait(MutationWait::Cancelling);
    assert!(!cancels(&shows(&source, &state).1), "once is enough");
    source.set_mutation_wait(MutationWait::Long { cancellable: false });
    assert!(!cancels(&shows(&source, &state).1));

    source.set_mutation(None);
    source.set_error(Some(MutationProblem {
        headline: "Commit could not be created.".into(),
        cause: "format failed".into(),
        output: Some("license passed\nformat failed".into()),
        behind: false,
    }));
    let (_, actions) = shows(&source, &state);
    let toggle = actions
        .iter()
        .find(|action| matches!(action, SidebarAction::ToggleGitOutput { .. }))
        .expect("the rest of the output is one press away");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, SidebarAction::CopyGitOutput { .. }))
    );
    assert!(!state.git_output_shown);
    state.apply(toggle);
    assert!(state.git_output_shown);
    let (names, _) = shows(&source, &state);
    assert!(
        names.iter().any(|name| name == "Hide Git output"),
        "{names:?}"
    );
}

/// The branch's pull: a fetch while nothing is known to pull, a fast-forward
/// when the branch has nothing of its own, and otherwise a question.
#[test]
fn the_panel_fetches_pulls_or_asks_how_to() {
    let renderer = headless_renderer();
    let mut state = panel_state(&panel_model());
    let standing = |ahead, behind| {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead,
            behind,
        };
        SourceControlModel::ready(main_key(), &snapshot)
    };
    let shows = |source: &SourceControlModel, state: &SidebarState| {
        let mut model = panel_model();
        model.source_control = Some(source.clone());
        (
            accessible_names(&renderer, git_panel(&model, state, 380.0, false)),
            frame_enter_presses(&renderer, git_panel(&model, state, 380.0, false)),
        )
    };
    let pulls = |actions: &[SidebarAction]| {
        actions
            .iter()
            .filter_map(|action| match action {
                SidebarAction::Pull { how, remote, .. } => {
                    assert_eq!(remote, "origin");
                    Some(*how)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let says = |names: &[String], wanted: &str| names.iter().any(|name| name == wanted);

    for (ahead, behind) in [(0, 0), (2, 0)] {
        let (names, actions) = shows(&standing(ahead, behind), &state);
        assert!(says(&names, "Fetch from origin"), "{names:?}");
        assert!(actions.iter().any(
            |action| matches!(action, SidebarAction::Fetch { remote, .. } if remote == "origin")
        ));
        assert_eq!(pulls(&actions), []);
    }

    let (names, actions) = shows(&standing(0, 3), &state);
    assert!(says(&names, "Pull 3 commits from origin/main"), "{names:?}");
    assert_eq!(pulls(&actions), [PullHow::FastForward]);

    let diverged = standing(2, 1);
    let (names, actions) = shows(&diverged, &state);
    assert!(says(&names, "Pull 1 commit from origin/main…"), "{names:?}");
    assert_eq!(pulls(&actions), [], "it asks first");
    let ask = actions
        .iter()
        .find(|action| matches!(action, SidebarAction::TogglePullChoice { .. }))
        .expect("the question is one press away");
    state.apply(ask);
    let (_, actions) = shows(&diverged, &state);
    assert_eq!(pulls(&actions), [PullHow::Rebase, PullHow::Merge]);
    let mut busy = diverged.clone();
    busy.set_mutation(Some(MutationKind::Stage));
    assert_eq!(pulls(&shows(&busy, &state).1), []);
    // Git refuses to rebase over uncommitted changes, so it isn't offered.
    let mut edited = snapshot();
    edited.status.tracking = diverged.tracking.clone();
    edited.status.entries = vec![changed(
        repo_path("a.rs"),
        ChangeArea::Unstaged,
        ChangeKind::Modified,
        None,
    )];
    let (names, uncommitted) = shows(&SourceControlModel::ready(main_key(), &edited), &state);
    assert_eq!(pulls(&uncommitted), [PullHow::Merge]);
    assert!(
        says(&names, "Commit or stash your changes to rebase."),
        "{names:?}"
    );
    // Someone else joined them meanwhile, so nothing is left to ask.
    assert_eq!(pulls(&shows(&standing(3, 0), &state).1), []);
    state.settle_pull_choice(&diverged);
    assert!(state.asks_how_to_pull(&diverged.key), "it still applies");
    state.settle_pull_choice(&standing(3, 0));
    assert!(!state.asks_how_to_pull(&diverged.key), "it doesn't return");
    state.apply(ask);

    let pull = actions
        .iter()
        .find(|action| matches!(action, SidebarAction::Pull { .. }))
        .unwrap();
    state.apply(pull);
    assert!(!state.asks_how_to_pull(&diverged.key), "it was answered");
}

/// A refused push leaves the last fetch's counts as they were, so the ways
/// on are offered beside the refusal rather than only once one is known.
#[test]
fn a_push_refused_for_missing_commits_offers_to_pull_them() {
    let renderer = headless_renderer();
    let state = panel_state(&panel_model());
    let clean = |branch: &str, replaced| {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        snapshot.upstream_replaced = replaced;
        if let HeadState::Branch { name, .. } = &mut snapshot.status.head {
            *name = branch.into();
        }
        let head = snapshot.local_refs.iter_mut().find(|record| record.head);
        head.unwrap().name = ValidatedRefName::parse(format!("refs/heads/{branch}")).unwrap();
        SourceControlModel::ready(main_key(), &snapshot)
    };
    let refused = |mut source: SourceControlModel, behind| {
        source.error = Some(MutationProblem {
            headline: "Couldn't push.".into(),
            cause: String::new(),
            output: None,
            behind,
        });
        source
    };
    let shows = |source: SourceControlModel| {
        let mut model = panel_model();
        model.source_control = Some(source);
        let pulls = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false))
            .into_iter()
            .filter(|action| matches!(action, SidebarAction::Pull { .. }))
            .count();
        let names = accessible_names(&renderer, git_panel(&model, &state, 380.0, false));
        (pulls, names.join("\n"))
    };
    // Each pressed by keyboard, in a narrow panel.
    let copies = |source: SourceControlModel| {
        let mut model = panel_model();
        model.source_control = Some(source);
        let mut commands =
            frame_enter_presses_at_width(&renderer, git_panel(&model, &state, 240.0, false), 240.0)
                .into_iter()
                .filter_map(|action| match action {
                    SidebarAction::CopyCommand { command, .. } => Some(command),
                    _ => None,
                })
                .collect::<Vec<_>>();
        commands.dedup();
        commands
    };
    assert_eq!(shows(refused(clean("main", 0), true)).0, 2);
    assert_eq!(
        shows(refused(clean("main", 0), false)).0,
        0,
        "a hook's refusal is not solved by it"
    );
    // Joining them would undo the amend that made the remote refuse.
    let (pulls, names) = shows(refused(clean("main", 1), true));
    assert_eq!(pulls, 0);
    assert!(
        names.contains(
            "main dropped 1 commit of origin/main. Pulling would bring it back. In a terminal, this deletes it"
        ),
        "{names}"
    );
    let push = "git push --force-with-lease=main:aaaaaaaaaaaa origin main:main";
    assert_eq!(copies(refused(clean("main", 1), true)), [push]);
    // The name is another's to choose, and the command is pasted.
    assert_eq!(
        copies(refused(clean("a;id", 1), true)),
        ["git push --force-with-lease=main:aaaaaaaaaaaa origin 'a;id:main'"]
    );
    // Nor is a command given that couldn't name what it deletes.
    let mut unknown = clean("main", 1);
    unknown.upstream_oid = None;
    let unknown = refused(unknown, true);
    assert_eq!(copies(unknown.clone()), Vec::<String>::new());
    let (_, names) = shows(unknown);
    assert!(
        names.contains("Replacing origin/main in a terminal deletes it"),
        "{names}"
    );
    // As where the branch was switched while it was read.
    let mut switched = snapshot();
    if let HeadState::Branch { name, .. } = &mut switched.status.head {
        *name = "other".into();
    }
    let switched = SourceControlModel::ready(main_key(), &switched);
    assert_eq!(switched.upstream_oid, None);
    // Without an upstream there is nothing to pull from, only words.
    let mut unpublished = clean("main", 0);
    unpublished.upstream = None;
    let (pulls, names) = shows(refused(unpublished, true));
    assert_eq!(pulls, 0);
    assert!(names.contains("Publish it under another name"), "{names}");
    // Nor would replacing them be safe with someone else's on top, which the
    // branch has to take up first.
    let mut shared = clean("main", 1);
    shared.tracking = TrackingState::Compared {
        upstream: "refs/remotes/origin/main".into(),
        ahead: 1,
        behind: 3,
    };
    let shared = |others: Option<&[u8]>| {
        let mut shared = shared.clone();
        shared.upstream_others = others.map(|seeds| UpstreamOthers {
            missing: seeds.iter().copied().map(oid_of).collect(),
            noted: false,
        });
        refused(shared, true)
    };
    let (pulls, names) = shows(shared(Some(&[0xbb, 0xcc])));
    assert_eq!(pulls, 0);
    assert!(
        names.contains("origin/main also has 2 commits from elsewhere."),
        "{names}"
    );
    // The push waits for the copies, and is not offered beside them.
    let bring =
        |commits: &str| format!("git switch main && git cherry-pick -x {commits} && {push}");
    assert_eq!(
        copies(shared(Some(&[0xbb, 0xcc]))),
        [bring("bbbbbbbbbbbb cccccccccccc")]
    );
    // With one brought over, only the other is left to name.
    let one = shared(Some(&[0xcc]));
    assert_eq!(copies(one.clone()), [bring("cccccccccccc")]);
    let (_, names) = shows(one);
    assert!(
        names.contains("also has 1 commit from elsewhere"),
        "{names}"
    );
    let (_, names) = shows(shared(Some(&[])));
    assert!(names.contains("has the changes of the rest"), "{names}");
    assert_eq!(copies(shared(Some(&[]))), [push]);
    // A mark says nothing of what the copy kept.
    let marked = |seeds: &[u8]| {
        let mut marked = shared(Some(seeds));
        if let Some(others) = &mut marked.upstream_others {
            others.noted = true;
        }
        marked
    };
    let (_, names) = shows(marked(&[]));
    assert!(names.contains("marked as copies of the rest"), "{names}");
    assert!(!names.contains("has the changes"), "{names}");
    assert_eq!(copies(marked(&[])), [push]);
    let (_, names) = shows(marked(&[0xcc]));
    assert!(names.contains("marked as copies of others"), "{names}");
    // Nothing here can tell whether what a list shows was brought over.
    assert_eq!(copies(shared(None)), ["git log main..aaaaaaaaaaaa"]);
    let (_, names) = shows(shared(None));
    assert!(!names.contains("git push"), "{names}");
    // Read again, the offer stays with the refusal, and only on its branch.
    let reread = |branch: &str| {
        let mut next = clean(branch, 0);
        refused(clean("main", 0), true).carry_mutation_into(&mut next);
        assert!(next.error.is_some(), "the refusal is still to be read");
        shows(next).0
    };
    assert_eq!(reread("main"), 2);
    assert_eq!(reread("other"), 0);
}

/// The panel over several states, keeping its widgets' state between them as
/// the window does.
struct PanelKeys {
    renderer: cosmic::Renderer,
    state: SidebarState,
    tree: Option<Tree>,
    height: f32,
    modal_open: bool,
    /// Held with every key pressed.
    modifiers: cosmic::iced::keyboard::Modifiers,
    /// Whether the panel kept any of the last events for itself.
    captured: bool,
}

impl PanelKeys {
    fn new() -> Self {
        Self {
            renderer: headless_renderer(),
            state: panel_state(&panel_model()),
            tree: None,
            height: 4_000.0,
            modal_open: false,
            modifiers: cosmic::iced::keyboard::Modifiers::empty(),
            captured: false,
        }
    }

    /// With files under their folders.
    fn tree() -> Self {
        let mut panel = Self::new();
        panel.state.apply(&SidebarAction::SetChangeListMode {
            key: main_key(),
            mode: FileListMode::Tree,
        });
        panel
    }

    /// Draws `source`, then presses each of `keys` in turn on it and returns
    /// what they asked for. `operation`, when given, runs between the two.
    fn show(
        &mut self,
        source: &SourceControlModel,
        operation: Option<&mut dyn cosmic::iced::advanced::widget::Operation>,
        keys: &[(cosmic::iced::keyboard::Key, bool)],
    ) -> Vec<SidebarAction> {
        use cosmic::iced::{Event, advanced::mouse, keyboard};

        let keys: Vec<_> = keys
            .iter()
            .map(|(key, repeat)| {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: key.clone(),
                    modified_key: key.clone(),
                    physical_key: keyboard::key::Physical::Unidentified(
                        keyboard::key::NativeCode::Unidentified,
                    ),
                    location: keyboard::Location::Standard,
                    modifiers: self.modifiers,
                    text: None,
                    repeat: *repeat,
                })
            })
            .collect();
        self.send(source, operation, mouse::Cursor::Unavailable, keys)
    }

    /// As [`Self::show`], for any `events` with the pointer at `cursor`.
    fn send(
        &mut self,
        source: &SourceControlModel,
        operation: Option<&mut dyn cosmic::iced::advanced::widget::Operation>,
        cursor: cosmic::iced::advanced::mouse::Cursor,
        events: Vec<cosmic::iced::Event>,
    ) -> Vec<SidebarAction> {
        use cosmic::iced::advanced::{Shell, clipboard};
        use cosmic::iced::{Event, Rectangle, time::Instant, window};

        let mut model = panel_model();
        model.source_control = Some(source.clone());
        let mut element = git_panel(&model, &self.state, 380.0, self.modal_open);
        let mut tree = self
            .tree
            .take()
            .unwrap_or_else(|| Tree::new(element.as_widget()));
        tree.diff(element.as_widget_mut());
        let viewport = Rectangle::with_size(Size::new(380.0, self.height));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &self.renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut messages = Vec::new();
        let mut captured = false;
        let mut send = |element: &mut Element<'_, SidebarAction>, tree: &mut Tree, event| {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(&node),
                cursor,
                &self.renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            captured |= shell.is_event_captured();
        };
        let frame = Event::Window(window::Event::RedrawRequested(Instant::now()));
        send(&mut element, &mut tree, frame);
        if let Some(operation) = operation {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &self.renderer,
                operation,
            );
        }
        for event in events {
            send(&mut element, &mut tree, event);
        }
        self.tree = Some(tree);
        self.captured = captured;
        // The commit box drops its text selection whenever the keyboard is
        // elsewhere, which asks nothing about the files.
        messages
            .retain(|message| !matches!(message, SidebarAction::CommitSubjectEditorAction { .. }));
        messages
    }

    fn press(
        &mut self,
        source: &SourceControlModel,
        key: cosmic::iced::keyboard::Key,
    ) -> Vec<SidebarAction> {
        self.show(source, None, &[(key, false)])
    }

    /// Presses the row of `path` in `area` with `modifiers` held.
    fn click(
        &mut self,
        source: &SourceControlModel,
        area: ChangeArea,
        path: &str,
        modifiers: cosmic::iced::keyboard::Modifiers,
    ) -> Vec<SidebarAction> {
        use cosmic::iced::{Event, Point, advanced::mouse, keyboard};

        let mark = change_row_mark(
            &source.key,
            PanelSection::for_area(area),
            crate::interaction::RowKind::Item,
            repo_path(path),
        );
        let mut found = MarkedControls::default();
        self.show(source, Some(&mut found), &[]);
        let row = found.controls.iter().find(|row| row.mark == mark);
        let middle = row.expect("the row is listed").middle;
        self.send(
            source,
            None,
            mouse::Cursor::Available(Point::new(100.0, middle)),
            vec![
                Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers)),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Keyboard(keyboard::Event::ModifiersChanged(
                    keyboard::Modifiers::empty(),
                )),
            ],
        )
    }

    /// Answers `asked` as the application does, the keyboard included.
    fn answer(&mut self, source: &SourceControlModel, asked: &[SidebarAction]) {
        use cosmic::iced::advanced::widget::operation::Outcome;
        use cosmic::iced::futures::{FutureExt as _, StreamExt as _};

        answer_picks(source, &mut self.state, asked);
        for action in asked {
            let SidebarAction::SelectChanges {
                key,
                area,
                path,
                gesture,
                ..
            } = action
            else {
                continue;
            };
            let task: cosmic::iced::Task<()> = focus_picked_row(None, key, *area, path, *gesture);
            let Some(mut actions) = cosmic::iced::runtime::task::into_stream(task) else {
                continue;
            };
            let Some(Some(cosmic::iced::runtime::Action::Widget(mut walk))) =
                actions.next().now_or_never()
            else {
                panic!("it asks the widgets");
            };
            loop {
                self.show(source, Some(walk.as_mut()), &[]);
                match walk.finish() {
                    Outcome::Chain(next) => walk = next,
                    _ => break,
                }
            }
        }
    }

    /// Presses Space and says what that stages or unstages.
    fn space(&mut self, source: &SourceControlModel) -> Option<(&'static str, String)> {
        let asked = self.press(source, cosmic::iced::keyboard::Key::Character(" ".into()));
        assert!(asked.len() <= 1, "{asked:?}");
        asked.into_iter().next().map(|action| match action {
            SidebarAction::Stage { selection, .. } => {
                ("stage", selection[0].path.display().into_owned())
            }
            SidebarAction::Unstage { selection, .. } => {
                ("unstage", selection[0].path.display().into_owned())
            }
            picked @ SidebarAction::ChangePicked { .. } => {
                match resolve_group_command(&self.state, source, &picked) {
                    Some(SidebarAction::Stage { selection, .. }) => {
                        ("stage", format!("{} picked", selection.len()))
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        })
    }

    /// The control the keyboard is on.
    fn focused(&mut self, source: &SourceControlModel) -> Option<FocusedRow> {
        let mut found = MarkedControls::default();
        self.show(source, Some(&mut found), &[]);
        found.focused.map(|index| found.controls[index])
    }

    /// Puts the keyboard on a control of the file at `path` in `area`.
    fn focus(&mut self, source: &SourceControlModel, area: ChangeArea, path: &str, control: u8) {
        let mark = change_row_mark(
            &source.key,
            PanelSection::for_area(area),
            crate::interaction::RowKind::Item,
            repo_path(path),
        )
        .control(control);
        let mut focus = MarkedControls {
            target: Some(mark),
            ..MarkedControls::default()
        };
        self.show(source, Some(&mut focus), &[]);
        assert!(focus.focused.is_some(), "{path} takes the keyboard");
    }
}

#[derive(Clone, Copy, Debug)]
struct FocusedRow {
    mark: crate::interaction::RowMark,
    /// How far the row's top and bottom lie from the top of what is in view,
    /// and how high that is.
    top: f32,
    bottom: f32,
    view: f32,
    /// The middle of the row, from the top of the panel.
    middle: f32,
}

/// Reads the panel's marked controls, focusing the one that is `target`.
#[derive(Default)]
struct MarkedControls {
    target: Option<crate::interaction::RowMark>,
    controls: Vec<FocusedRow>,
    focused: Option<usize>,
    marked: bool,
    view: Option<(cosmic::iced::Rectangle, f32)>,
}

impl cosmic::iced::advanced::widget::Operation for MarkedControls {
    fn traverse(
        &mut self,
        operate: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        operate(self);
    }
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        bounds: cosmic::iced::Rectangle,
        _content: cosmic::iced::Rectangle,
        translation: cosmic::iced::Vector,
        _state: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
    ) {
        self.view = Some((bounds, translation.y));
    }
    fn custom(
        &mut self,
        _id: Option<&Id>,
        bounds: cosmic::iced::Rectangle,
        state: &mut dyn std::any::Any,
    ) {
        if let (Some(mark), Some((view, offset))) = (
            state.downcast_ref::<crate::interaction::RowMark>(),
            self.view,
        ) {
            let top = bounds.y - view.y - offset;
            self.controls.push(FocusedRow {
                mark: *mark,
                top,
                bottom: top + bounds.height,
                view: view.height,
                middle: view.y + top + bounds.height / 2.0,
            });
            self.marked = true;
        }
    }
    fn focusable(
        &mut self,
        _id: Option<&Id>,
        _bounds: cosmic::iced::Rectangle,
        state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
    ) {
        let marked = std::mem::take(&mut self.marked)
            .then(|| self.controls.len() - 1)
            .filter(|_| !self.controls.is_empty());
        if let Some(target) = self.target {
            if marked.is_some_and(|index| self.controls[index].mark == target) {
                state.focus();
            } else {
                state.unfocus();
            }
        }
        if state.is_focused() {
            self.focused = marked;
        }
    }
}

/// Scrolls to the start without the keyboard, as the pointer does.
struct ToTop;

impl cosmic::iced::advanced::widget::Operation for ToTop {
    fn traverse(
        &mut self,
        operate: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        operate(self);
    }
    fn scrollable(
        &mut self,
        _id: Option<&Id>,
        _bounds: cosmic::iced::Rectangle,
        _content: cosmic::iced::Rectangle,
        _translation: cosmic::iced::Vector,
        state: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
    ) {
        state.scroll_to(
            cosmic::iced::advanced::widget::operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(0.0),
            },
        );
    }
}

fn changed_files(staged: &[&str], unstaged: &[&str]) -> SourceControlModel {
    let mut snapshot = snapshot();
    let entries = |paths: &[&str], area| {
        paths
            .iter()
            .map(|path| changed(repo_path(path), area, ChangeKind::Modified, None))
            .collect::<Vec<_>>()
    };
    snapshot.status.entries = entries(staged, ChangeArea::Staged);
    snapshot
        .status
        .entries
        .extend(entries(unstaged, ChangeArea::Unstaged));
    SourceControlModel::ready(main_key(), &snapshot)
}

#[test]
fn space_stages_one_file_after_another_and_delete_asks_about_the_focused_one() {
    use cosmic::iced::keyboard::{Key, key::Named};

    let mut source = changed_files(&[], &["a.rs", "b.rs", "c.rs"]);
    let mut panel = PanelKeys::new();
    assert_eq!(panel.space(&source), None);
    panel.focus(&source, ChangeArea::Unstaged, "a.rs", 0);
    let stage = |path: &str| Some(("stage", path.to_owned()));
    assert_eq!(panel.space(&source), stage("a.rs"));
    assert!(
        panel
            .show(&source, None, &[(Key::Character(" ".into()), true)])
            .is_empty(),
        "a held key does not run on"
    );

    // Git has the file, so its row answers no key, and keeps the keyboard.
    source.set_mutation(Some(MutationKind::Stage));
    let mut clicks = IndexClicks::default();
    clicks.extend(false, [repo_path("a.rs")]);
    source.set_index_clicks(Some(Arc::new(clicks)));
    assert_eq!(panel.space(&source), None);
    assert!(
        panel.captured,
        "left to the window, Space would press the row and open the file"
    );
    assert!(panel.press(&source, Key::Named(Named::Delete)).is_empty());

    // It has left for a section that wasn't there, and the next one has the
    // keyboard.
    assert_eq!(
        panel.space(&changed_files(&["a.rs"], &["b.rs", "c.rs"])),
        stage("b.rs")
    );
    let source = changed_files(&["a.rs", "b.rs"], &["c.rs"]);
    for key in [Named::Delete, Named::Backspace] {
        let asked = panel.press(&source, Key::Named(key));
        assert!(
            matches!(&*asked, [SidebarAction::RequestDiscard { request, .. }]
                if request.tracked.len() == 1 && request.tracked[0].path == repo_path("c.rs")),
            "{asked:?}"
        );
    }

    // The last one leaves the keyboard on a heading: never on a staged file,
    // which the same key would unstage.
    let source = changed_files(&["a.rs", "b.rs", "c.rs"], &[]);
    assert_eq!(panel.space(&source), None);
    assert_eq!(
        panel.focused(&source).unwrap().mark.kind,
        crate::interaction::RowKind::Heading
    );
    // From there the arrow keys go on into the staged files.
    panel.press(&source, Key::Named(Named::ArrowDown));
    assert_eq!(panel.space(&source), Some(("unstage", "a.rs".to_owned())));
}

#[test]
fn staging_goes_on_from_the_changed_files_to_the_new_ones() {
    let source = |unstaged: &[&str]| {
        let mut snapshot = snapshot();
        let entry = |path: &str, area, kind| changed(repo_path(path), area, kind, None);
        snapshot.status.entries = unstaged
            .iter()
            .map(|path| entry(path, ChangeArea::Unstaged, ChangeKind::Modified))
            .chain([
                entry("s.rs", ChangeArea::Staged, ChangeKind::Modified),
                entry("new.rs", ChangeArea::Untracked, ChangeKind::Untracked),
            ])
            .collect();
        SourceControlModel::ready(main_key(), &snapshot)
    };
    let mut panel = PanelKeys::new();
    panel.focus(&source(&["a.rs"]), ChangeArea::Unstaged, "a.rs", 0);
    assert_eq!(
        panel.space(&source(&["a.rs"])),
        Some(("stage", "a.rs".into()))
    );
    assert_eq!(panel.space(&source(&[])), Some(("stage", "new.rs".into())));
}

/// The control with the keyboard, by its ID.
#[derive(Default)]
struct FocusedId(Option<Id>);

impl cosmic::iced::advanced::widget::Operation for FocusedId {
    fn traverse(
        &mut self,
        operate: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        operate(self);
    }
    fn focusable(
        &mut self,
        id: Option<&Id>,
        _bounds: cosmic::iced::Rectangle,
        state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
    ) {
        if state.is_focused() {
            self.0 = id.cloned();
        }
    }
}

impl PanelKeys {
    /// Puts the keyboard on the control named `id`.
    fn focus_control(&mut self, source: &SourceControlModel, id: &Id) {
        use cosmic::iced::advanced::widget::operation::focusable;
        self.show(source, Some(&mut focusable::focus::<()>(id.clone())), &[]);
        assert_eq!(self.focused_id(source).as_ref(), Some(id));
    }

    fn focused_id(&mut self, source: &SourceControlModel) -> Option<Id> {
        let mut found = FocusedId::default();
        self.show(source, Some(&mut found), &[]);
        found.0
    }

    /// Offers to undo the discard of `path`.
    fn offer_undo(&mut self, path: &str) {
        self.state.offer_discard_undo(
            &main_key(),
            SavedDiscard {
                recovery: path.into(),
                paths: vec![repo_path(path)],
                conflict: false,
            },
        );
    }

    fn withdraw_undo(&mut self, path: &str) {
        self.state.apply(&SidebarAction::DismissDiscardUndo {
            key: main_key(),
            recovery: path.into(),
        });
    }

    /// The file in `area` whose row has the keyboard is `path`.
    fn assert_on(&mut self, source: &SourceControlModel, area: ChangeArea, path: &str) {
        let expected = change_row_mark(
            &source.key,
            PanelSection::for_area(area),
            crate::interaction::RowKind::Item,
            repo_path(path),
        );
        let focused = self.focused(source).map(|row| row.mark);
        assert_eq!(focused, Some(expected), "{path}");
    }
}

fn undo_control() -> Id {
    worktree_panel::discard_undo_id(PanelScope::Standalone, &main_key())
}

/// Undo keeps the keyboard while the file is put back, and the file's row has
/// it once the list shows it, which is after the offer has gone.
#[test]
fn undoing_a_discard_puts_the_keyboard_on_the_restored_file() {
    use cosmic::iced::keyboard::{Key, key::Named};
    #[derive(Clone, Copy)]
    enum Then {
        Waits,
        PressesAKey,
        LeavesThePanel,
    }
    for then in [Then::Waits, Then::PressesAKey, Then::LeavesThePanel] {
        let mut source = changed_files(&[], &["a.rs", "c.rs"]);
        let mut panel = PanelKeys::new();
        panel.offer_undo("b.rs");
        panel.focus_control(&source, &undo_control());
        let asked = panel.press(&source, Key::Named(Named::Enter));
        assert!(
            matches!(&*asked, [SidebarAction::UndoDiscard { .. }]),
            "{asked:?}"
        );
        source.set_mutation(Some(MutationKind::RestoreDiscarded));
        assert_eq!(panel.focused_id(&source), Some(undo_control()));

        panel.withdraw_undo("b.rs");
        source.set_mutation(None);
        panel.assert_on(&source, ChangeArea::Unstaged, "a.rs");
        match then {
            Then::Waits => {}
            Then::PressesAKey => drop(panel.press(&source, Key::Character("x".into()))),
            Then::LeavesThePanel => {
                use cosmic::iced::advanced::widget::operation::focusable;
                let elsewhere = &mut focusable::focus::<()>(Id::new("elsewhere"));
                panel.show(&source, Some(elsewhere), &[]);
            }
        }
        let source = changed_files(&[], &["a.rs", "b.rs", "c.rs"]);
        match then {
            Then::Waits => panel.assert_on(&source, ChangeArea::Unstaged, "b.rs"),
            Then::PressesAKey => panel.assert_on(&source, ChangeArea::Unstaged, "a.rs"),
            Then::LeavesThePanel => assert_eq!(panel.focused_id(&source), None),
        }
    }
}

#[test]
fn dismissing_an_offer_puts_the_keyboard_on_the_row_that_had_it() {
    use cosmic::iced::keyboard::{Key, key::Named};
    let dismiss = Id::new(format!(
        "panel.discard-undo.dismiss.{}",
        main_key().worktree_id
    ));
    let source = changed_files(&["s.rs"], &["a.rs", "c.rs"]);
    let mut panel = PanelKeys::new();
    panel.offer_undo("older.rs");
    panel.offer_undo("b.rs");
    panel.focus(&source, ChangeArea::Unstaged, "c.rs", 0);
    panel.focus_control(&source, &dismiss);
    for action in panel.press(&source, Key::Named(Named::Enter)) {
        panel.state.apply(&action);
    }
    // The offer behind it is another one, which the same key pressed twice
    // must not dismiss.
    assert!(panel.state.discard_undo(&main_key()).is_some());
    panel.assert_on(&source, ChangeArea::Unstaged, "c.rs");

    // With no file listed, the open view's tab stands in.
    let clean = changed_files(&[], &[]);
    let mut panel = PanelKeys::new();
    panel.offer_undo("b.rs");
    panel.focus_control(&clean, &dismiss);
    panel.withdraw_undo("b.rs");
    assert_eq!(
        panel.focused_id(&clean).as_ref(),
        Some(clean.chrome.changes_tab_id(ChangesTab::Changes))
    );
}

/// The commit box goes with the last change, its description with the
/// message, and the publish form with what it was opened for.
#[test]
fn a_control_that_goes_once_used_leaves_the_keyboard_on_the_rows() {
    let key = main_key();
    let message = |message: &str| SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: message.to_owned(),
    };
    let both = changed_files(&["s.rs"], &["a.rs"]);
    let clean = changed_files(&[], &[]);
    let id = key.worktree_id;
    for control in [
        "panel.commit.message",
        "panel.commit.description",
        "panel.commit",
    ] {
        let mut panel = PanelKeys::new();
        panel.state.apply(&message("Fix it"));
        panel.focus_control(&both, &PanelScope::Standalone.entity(control, id));
        panel.state.apply(&message(""));
        assert_eq!(
            panel.focused_id(&clean).as_ref(),
            Some(clean.chrome.changes_tab_id(ChangesTab::Changes)),
            "{control}"
        );
    }

    let left = changed_files(&[], &["a.rs"]);
    let mut panel = PanelKeys::new();
    panel.state.apply(&message("Fix it"));
    panel.focus_control(
        &both,
        &PanelScope::Standalone.entity("panel.commit.description", id),
    );
    panel.state.apply(&message(""));
    panel.assert_on(&left, ChangeArea::Unstaged, "a.rs");

    let mut panel = PanelKeys::new();
    panel.state.apply(&SidebarAction::OpenPublish {
        key: key.clone(),
        branch: ValidatedBranchName::parse("topic").unwrap(),
        remotes: vec!["origin".into()],
    });
    panel.focus_control(&left, &publish_branch_focus_id(&key));
    panel
        .state
        .apply(&SidebarAction::CancelPublish { key: key.clone() });
    panel.assert_on(&left, ChangeArea::Unstaged, "a.rs");
}

/// Its files are what someone who restored a stash wants next, and the same
/// key pressed again must not restore another over them. Someone who deletes
/// one may well go on to the next.
#[test]
fn a_stash_that_goes_leaves_the_keyboard_on_the_files_or_the_next_delete() {
    let stash = |seed: u8| Stash {
        oid: oid_of(seed),
        branch: Some("main".into()),
        message: format!("stash {seed}"),
        unix_seconds: 0,
    };
    let button = |command, seed: u8| {
        let suffix = format!("{}.{}", main_key().worktree_id, oid_of(seed).as_str());
        PanelScope::Standalone.entity(command, suffix)
    };
    let restore = |seed| button("panel.stash.restore", seed);
    let delete = |seed| button("panel.stash.delete", seed);
    let list = |panel: &mut PanelKeys, seeds: &[u8]| {
        panel.state.apply(&SidebarAction::StashesRead {
            key: main_key(),
            stashes: Some(seeds.iter().map(|seed| stash(*seed)).collect()),
        });
    };
    let idle = changed_files(&[], &["a.rs"]);
    let clean = changed_files(&[], &[]);
    for (control, kind) in [
        (restore(2), MutationKind::RestoreStash),
        (delete(2), MutationKind::DropStash),
    ] {
        let mut panel = PanelKeys::new();
        list(&mut panel, &[1, 2, 3]);
        panel.focus_control(&idle, &control);
        // One made meanwhile takes the first place, and Git's work none.
        list(&mut panel, &[4, 1, 2, 3]);
        assert_eq!(panel.focused_id(&idle).as_ref(), Some(&control));
        let mut source = idle.clone();
        source.set_mutation(Some(kind));
        assert_eq!(panel.focused_id(&source).as_ref(), Some(&control));
        assert!(!crate::interaction::keyboard_handed_on());

        list(&mut panel, &[4, 1, 3]);
        if kind == MutationKind::RestoreStash {
            panel.assert_on(&idle, ChangeArea::Unstaged, "a.rs");
        } else {
            assert_eq!(panel.focused_id(&idle), Some(delete(3)));
            assert!(crate::interaction::keyboard_handed_on());
            list(&mut panel, &[4, 1]);
            assert_eq!(panel.focused_id(&idle), Some(delete(1)));
            list(&mut panel, &[]);
            panel.assert_on(&idle, ChangeArea::Unstaged, "a.rs");
        }
        crate::interaction::note_reader_moved_on();

        // With no file listed, the open view's tab stands in.
        let mut panel = PanelKeys::new();
        list(&mut panel, &[2]);
        panel.focus_control(&clean, &control);
        list(&mut panel, &[]);
        assert_eq!(
            panel.focused_id(&clean).as_ref(),
            Some(clean.chrome.changes_tab_id(ChangesTab::Changes)),
            "{kind:?}"
        );
        assert!(!crate::interaction::keyboard_handed_on());
    }

    // Nor does it go to another stash the keyboard was on before.
    let mut panel = PanelKeys::new();
    list(&mut panel, &[1, 2]);
    panel.focus_control(&idle, &delete(1));
    panel.focus_control(
        &idle,
        &PanelScope::Standalone.entity("panel.commit.message", main_key().worktree_id),
    );
    panel.focus_control(&idle, &restore(2));
    list(&mut panel, &[1]);
    panel.assert_on(&idle, ChangeArea::Unstaged, "a.rs");
}

/// Continue takes Skip's place in the banner, where the same key pressed
/// again would go on with the rest unasked.
#[test]
fn a_step_that_is_done_leaves_the_keyboard_on_the_files() {
    let stopped = |pending_commit: bool| {
        let mut snapshot = snapshot();
        snapshot.status.entries = vec![changed(
            repo_path("a.rs"),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        )];
        snapshot.operation = Some(crate::repository::InProgressOperation {
            pending_commit,
            ..picking(OperationKind::CherryPick)
        });
        SourceControlModel::ready(main_key(), &snapshot)
    };
    let button = |command| PanelScope::Standalone.entity(command, main_key().worktree_id);
    let (skips, continues) = (stopped(true), stopped(false));
    let over = changed_files(&[], &["a.rs"]);
    for (from, command, kind, to) in [
        (
            &skips,
            "panel.operation.skip",
            MutationKind::Skip,
            &continues,
        ),
        (&skips, "panel.operation.abort", MutationKind::Abort, &over),
        (
            &continues,
            "panel.operation.continue",
            MutationKind::Continue,
            &over,
        ),
    ] {
        let mut panel = PanelKeys::new();
        panel.focus_control(from, &button(command));
        let mut running = from.clone();
        running.set_mutation(Some(kind));
        assert_eq!(panel.focused_id(&running), Some(button(command)));
        panel.assert_on(to, ChangeArea::Unstaged, "a.rs");
    }

    // Abort, which the next step still offers, keeps it.
    let mut panel = PanelKeys::new();
    let abort = button("panel.operation.abort");
    panel.focus_control(&skips, &abort);
    assert_eq!(panel.focused_id(&continues), Some(abort));
}

#[test]
fn unticking_amend_with_nothing_to_commit_leaves_the_keyboard_in_the_panel() {
    let clean = changed_files(&[], &[]);
    let amend = |amend| SidebarAction::AmendChanged {
        key: main_key(),
        amend,
    };
    let mut panel = PanelKeys::new();
    panel.state.apply(&amend(true));
    panel.focus_control(
        &clean,
        &PanelScope::Standalone.entity("panel.commit.amend", main_key().worktree_id),
    );
    panel.state.apply(&amend(false));
    assert_eq!(
        panel.focused_id(&clean).as_ref(),
        Some(clean.chrome.changes_tab_id(ChangesTab::Changes))
    );
}

#[test]
fn a_cancelled_command_hands_the_keyboard_back_to_the_rows_as_it_ends() {
    let cancel = PanelScope::Standalone.entity("panel.mutation.cancel", main_key().worktree_id);
    let idle = changed_files(&["s.rs"], &["a.rs", "c.rs"]);
    for moves in [false, true] {
        let mut source = idle.clone();
        source.set_mutation(Some(MutationKind::Fetch));
        source.set_mutation_wait(MutationWait::Long { cancellable: true });
        let mut panel = PanelKeys::new();
        panel.focus(&source, ChangeArea::Unstaged, "a.rs", 0);
        panel.focus_control(&source, &cancel);
        source.set_mutation_wait(MutationWait::Cancelling);
        assert_eq!(panel.focused_id(&source).as_ref(), Some(&cancel));
        if moves {
            panel.focus(&source, ChangeArea::Staged, "s.rs", 0);
            panel.assert_on(&idle, ChangeArea::Staged, "s.rs");
        } else {
            panel.assert_on(&idle, ChangeArea::Unstaged, "a.rs");
        }
    }
}

#[test]
fn space_unstages_one_file_after_another() {
    let source = changed_files(&["a.rs", "b.rs"], &["c.rs"]);
    let mut panel = PanelKeys::new();
    panel.focus(&source, ChangeArea::Staged, "a.rs", 0);
    let unstage = |path: &str| Some(("unstage", path.to_owned()));
    assert_eq!(panel.space(&source), unstage("a.rs"));
    let source = changed_files(&["b.rs"], &["a.rs", "c.rs"]);
    assert_eq!(panel.space(&source), unstage("b.rs"));
}

/// The panel with files to pick, answering what they ask of the selection as
/// the application does.
fn answer_picks(source: &SourceControlModel, state: &mut SidebarState, actions: &[SidebarAction]) {
    for action in actions {
        if let SidebarAction::SelectChanges {
            area,
            path,
            gesture,
            open,
            ..
        } = action
        {
            let picked = state.select_changes(source, *area, path, *gesture, open.as_ref());
            state.pick_changes(picked.expect("the row is listed"));
        } else {
            state.apply(action);
        }
    }
}

fn picked_paths(source: &SourceControlModel, state: &SidebarState) -> Vec<String> {
    state
        .picked_changes(source)
        .into_iter()
        .map(|(_, row)| row.entry.path.display().into_owned())
        .collect()
}

/// Staged `s.rs`; unstaged `a.rs`, `src/b.rs` and `z.rs`; new `n.rs`.
fn files_to_pick() -> SourceControlModel {
    let mut snapshot = snapshot();
    snapshot.status.entries = [
        ("s.rs", ChangeArea::Staged, ChangeKind::Modified),
        ("a.rs", ChangeArea::Unstaged, ChangeKind::Modified),
        ("src/b.rs", ChangeArea::Unstaged, ChangeKind::Modified),
        ("z.rs", ChangeArea::Unstaged, ChangeKind::Modified),
        ("n.rs", ChangeArea::Untracked, ChangeKind::Untracked),
    ]
    .map(|(path, area, kind)| changed(repo_path(path), area, kind, None))
    .to_vec();
    SourceControlModel::ready(main_key(), &snapshot)
}

fn pick(
    state: &mut SidebarState,
    source: &SourceControlModel,
    area: ChangeArea,
    path: &str,
    gesture: ChangeGesture,
) {
    let picked = state.select_changes(source, area, &repo_path(path), gesture, None);
    state.pick_changes(picked.expect("the row is listed"));
}

#[test]
fn a_range_runs_over_folders_and_sections_but_never_to_the_other_side() {
    let source = files_to_pick();
    let mut state = PanelKeys::tree().state;
    let (staged, unstaged, untracked) = (
        ChangeArea::Staged,
        ChangeArea::Unstaged,
        ChangeArea::Untracked,
    );
    pick(&mut state, &source, unstaged, "a.rs", ChangeGesture::Anchor);
    assert_eq!(picked_paths(&source, &state), [""; 0]);
    let range = ChangeGesture::Range { extend: false };
    pick(&mut state, &source, untracked, "n.rs", range);
    let all: BTreeSet<_> = picked_paths(&source, &state).into_iter().collect();
    assert!(all.contains("a.rs") && all.contains("n.rs"), "{all:?}");
    assert!(!all.contains("s.rs") && !all.contains("src"), "{all:?}");

    // Back toward the anchor, the range shrinks.
    pick(&mut state, &source, unstaged, "a.rs", range);
    assert_eq!(picked_paths(&source, &state), ["a.rs"]);
    // Past the last file there is nothing more to add.
    pick(
        &mut state,
        &source,
        untracked,
        "n.rs",
        ChangeGesture::Toggle,
    );
    pick(
        &mut state,
        &source,
        untracked,
        "n.rs",
        ChangeGesture::Step { down: true },
    );
    assert_eq!(picked_paths(&source, &state), ["n.rs"]);

    pick(&mut state, &source, unstaged, "a.rs", ChangeGesture::Group);
    assert_eq!(picked_paths(&source, &state).len(), 3);
    // A file of the other side starts over.
    pick(&mut state, &source, staged, "s.rs", ChangeGesture::Toggle);
    assert_eq!(picked_paths(&source, &state), ["s.rs"]);
    pick(&mut state, &source, unstaged, "a.rs", range);
    assert_eq!(picked_paths(&source, &state), ["a.rs"]);
}

#[test]
fn a_picked_file_that_is_not_listed_as_it_was_is_never_acted_on() {
    let source = files_to_pick();
    let mut state = PanelKeys::tree().state;
    pick(
        &mut state,
        &source,
        ChangeArea::Unstaged,
        "a.rs",
        ChangeGesture::Group,
    );
    let stage = SidebarAction::ChangePicked {
        key: main_key(),
        command: ChangeGroupCommand::Stage,
    };
    let staged = |state: &SidebarState, source: &SourceControlModel| match resolve_group_command(
        state, source, &stage,
    ) {
        Some(SidebarAction::Stage { selection, .. }) => selection
            .into_iter()
            .map(|selection| selection.path.display().into_owned())
            .collect::<BTreeSet<_>>(),
        None => BTreeSet::new(),
        other => panic!("{other:?}"),
    };
    let named = |paths: &[&str]| -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    };
    assert_eq!(
        staged(&state, &source),
        named(&["a.rs", "src/b.rs", "z.rs"])
    );

    // Folded away, it can't be seen to be picked.
    let fold = SidebarAction::ToggleChangeDirectory {
        key: main_key(),
        scope: ChangeTreeScope::Area(ChangeArea::Unstaged),
        path: repo_path("src"),
        innermost: repo_path("src"),
    };
    state.apply(&fold);
    assert_eq!(staged(&state, &source), named(&["a.rs", "z.rs"]));
    state.apply(&fold);

    // An agent deletes one and commits another before the next read.
    let mut snapshot = snapshot();
    snapshot.status.entries = [
        ("a.rs", ChangeKind::Deleted),
        ("src/b.rs", ChangeKind::Modified),
    ]
    .map(|(path, kind)| changed(repo_path(path), ChangeArea::Unstaged, kind, None))
    .to_vec();
    let next = SourceControlModel::ready(main_key(), &snapshot);
    assert_eq!(staged(&state, &next), named(&["src/b.rs"]));
    state.retain_picked_changes(&next);
    assert_eq!(
        staged(&state, &source),
        named(&["src/b.rs"]),
        "one that comes back isn't picked"
    );

    // Neither is one of another worktree with the same files.
    let mut elsewhere = files_to_pick();
    elsewhere.key.worktree_id = WorktreeId::new();
    assert!(state.picked_changes(&elsewhere).is_empty());
}

#[test]
fn shift_and_the_arrow_keys_pick_files_that_one_key_stages_or_discards() {
    use cosmic::iced::keyboard::{Key, Modifiers, key::Named};

    let source = files_to_pick();
    let mut panel = PanelKeys::new();
    let held = |panel: &mut PanelKeys, modifiers, key: Key| {
        panel.modifiers = modifiers;
        let asked = panel.press(&source, key);
        panel.modifiers = Modifiers::empty();
        answer_picks(&source, &mut panel.state, &asked);
        asked.len()
    };
    let down = Key::Named(Named::ArrowDown);
    let listed: Vec<_> = source
        .group(ChangeArea::Unstaged)
        .unwrap()
        .listed()
        .map(|row| row.entry.path.display().into_owned())
        .collect();
    panel.focus(&source, ChangeArea::Unstaged, &listed[1], 0);
    assert_eq!(held(&mut panel, Modifiers::SHIFT, down.clone()), 1);
    assert_eq!(picked_paths(&source, &panel.state), listed[1..]);
    let on = panel.focused(&source).expect("a row has the keyboard").mark;
    let third = change_row_mark(
        &main_key(),
        PanelSection::Unstaged,
        crate::interaction::RowKind::Item,
        repo_path(&listed[2]),
    );
    assert_eq!(on, third, "the keyboard goes along");

    // On to the new files, over their heading.
    assert_eq!(held(&mut panel, Modifiers::SHIFT, down.clone()), 1);
    assert_eq!(picked_paths(&source, &panel.state).len(), 3);
    assert_eq!(panel.space(&source), Some(("stage", "3 picked".to_owned())));

    let asked = panel.press(&source, Key::Named(Named::Delete));
    let discard = resolve_group_command(&panel.state, &source, &asked[0]);
    let Some(SidebarAction::RequestDiscard { request, .. }) = discard else {
        panic!("{discard:?}");
    };
    assert!(!request.confirmed);
    assert_eq!(request.tracked.len(), 2);
    assert_eq!(request.untracked, [repo_path("n.rs")]);

    // Without Shift the arrows only move, and a file that isn't picked is
    // acted on alone.
    panel.press(&source, Key::Named(Named::Home));
    panel.focus(&source, ChangeArea::Unstaged, &listed[0], 0);
    assert_eq!(
        panel.space(&source),
        Some(("stage", listed[0].clone())),
        "{listed:?}"
    );
    assert_eq!(picked_paths(&source, &panel.state).len(), 3);

    let escape = panel.press(&source, Key::Named(Named::Escape));
    answer_picks(&source, &mut panel.state, &escape);
    assert_eq!(picked_paths(&source, &panel.state), [""; 0]);
    assert!(
        panel.press(&source, Key::Named(Named::Escape)).is_empty(),
        "with nothing picked it is left to the rest of the window"
    );

    assert_eq!(
        held(&mut panel, Modifiers::SHIFT, Key::Character(" ".into())),
        1
    );
    assert_eq!(picked_paths(&source, &panel.state), [listed[0].clone()]);
    assert_eq!(
        held(&mut panel, Modifiers::COMMAND, Key::Character("a".into())),
        1
    );
    assert_eq!(picked_paths(&source, &panel.state), listed);
}

#[test]
fn files_picked_with_the_pointer_are_what_the_next_key_is_for() {
    use cosmic::iced::keyboard::Modifiers;

    let source = files_to_pick();
    let mut panel = PanelKeys::new();
    // The keyboard is on another file, which nobody picks.
    panel.focus(&source, ChangeArea::Unstaged, "z.rs", 0);
    for (path, held) in [("a.rs", Modifiers::empty()), ("src/b.rs", Modifiers::CTRL)] {
        let asked = panel.click(&source, ChangeArea::Unstaged, path, held);
        assert_eq!(asked.len(), 1, "{asked:?}");
        // The press moves the focus to the list's own pane first, away from
        // the one that showed the open file.
        panel.state.select_file(&main_key(), None);
        panel.answer(&source, &asked);
        if held.is_empty() {
            // Letting go of the button opens it.
            panel.state.apply(&SidebarAction::OpenChange {
                key: main_key(),
                path: repo_path(path),
                area: ChangeArea::Unstaged,
            });
        }
    }
    assert_eq!(
        picked_paths(&source, &panel.state),
        ["src/b.rs", "a.rs"],
        "the open file goes with the next"
    );
    assert_eq!(panel.space(&source), Some(("stage", "2 picked".to_owned())));

    // Taking a file out leaves the rest, and a click alone picks none.
    let asked = panel.click(&source, ChangeArea::Unstaged, "a.rs", Modifiers::CTRL);
    panel.answer(&source, &asked);
    assert_eq!(picked_paths(&source, &panel.state), ["src/b.rs"]);
    // A range starts at the file clicked last, also one just taken out.
    let asked = panel.click(&source, ChangeArea::Untracked, "n.rs", Modifiers::SHIFT);
    panel.answer(&source, &asked);
    assert_eq!(
        picked_paths(&source, &panel.state),
        ["a.rs", "z.rs", "n.rs"]
    );
    let asked = panel.click(&source, ChangeArea::Unstaged, "z.rs", Modifiers::empty());
    panel.answer(&source, &asked);
    assert_eq!(picked_paths(&source, &panel.state), [""; 0]);
}

#[test]
fn a_changed_files_menu_is_about_the_files_picked_with_it() {
    let source = files_to_pick();
    let mut state = PanelKeys::new().state;
    let labels = |state: &SidebarState, area, path: &str| {
        let row = source.group(area).unwrap().visible_path(&repo_path(path));
        let row = row.unwrap();
        let is_picked = state.change_is_picked(&source.key, area, row);
        let picked = if is_picked {
            state.count_picked_changes(&source)
        } else {
            PickedChanges::default()
        };
        worktree_panel::change_menu(&source, area, row, is_picked, picked, FileMenus::default())
            .into_iter()
            .flatten()
            .map(|(label, _, action, _)| {
                assert!(action.is_some(), "{label}");
                label
            })
            .collect::<Vec<_>>()
    };
    let paths = ["Copy path", "Copy relative path", "Show in file manager"];
    let with_paths = |commands: &[&'static str]| [commands, &paths].concat();
    assert_eq!(
        labels(&state, ChangeArea::Unstaged, "a.rs"),
        with_paths(&["Open", "Stage", "Discard changes…", "Select", "Select all"])
    );
    assert_eq!(
        labels(&state, ChangeArea::Staged, "s.rs"),
        with_paths(&["Open", "Unstage", "Select", "Select all"])
    );
    pick(
        &mut state,
        &source,
        ChangeArea::Unstaged,
        "a.rs",
        ChangeGesture::Group,
    );
    assert_eq!(
        labels(&state, ChangeArea::Unstaged, "a.rs"),
        [
            "Stage 3 files",
            "Discard 3 files…",
            "Deselect",
            "Clear selection"
        ]
    );
    assert_eq!(
        labels(&state, ChangeArea::Untracked, "n.rs"),
        with_paths(&[
            "Open",
            "Stage",
            "Discard changes…",
            "Add to .gitignore",
            "Select",
            "Select all"
        ])
    );
}

/// It waits for Git's work on the checkout, and isn't offered for a name
/// that `.gitignore` has no way to hold.
#[test]
fn an_untracked_file_is_added_to_gitignore_from_its_menu() {
    let entry = |path: &str| {
        let kind = ChangeKind::Untracked;
        changed(repo_path(path), ChangeArea::Untracked, kind, None)
    };
    let mut snapshot = snapshot();
    snapshot.status.entries = vec![entry("n.rs"), entry("line\nbreak")];
    let mut source = SourceControlModel::ready(main_key(), &snapshot);
    let offered = |source: &SourceControlModel, path: &str| {
        let area = ChangeArea::Untracked;
        let rows = &source.group(area).unwrap().rows;
        let row = rows.iter().find(|row| row.entry.path == repo_path(path));
        let picked = PickedChanges::default();
        let menus = FileMenus::default();
        worktree_panel::change_menu(source, area, row.unwrap(), false, picked, menus)
            .into_iter()
            .flatten()
            .find(|(label, ..)| label == "Add to .gitignore")
            .map(|(_, _, action, _)| action)
    };
    assert!(matches!(
        offered(&source, "n.rs"),
        Some(Some(SidebarAction::FileCommand { path, command: FileCommand::AddToGitignore, .. }))
            if path == repo_path("n.rs")
    ));
    assert_eq!(offered(&source, "line\nbreak"), None);
    source.set_mutation(Some(MutationKind::Fetch));
    assert_eq!(offered(&source, "n.rs"), Some(None));
}

#[test]
fn the_keyboard_stays_on_its_file_as_others_come_and_go_above_it() {
    let source = changed_files(&["s.rs"], &["b.rs", "d.rs", "e.rs"]);
    let mut panel = PanelKeys::new();
    panel.focus(&source, ChangeArea::Unstaged, "d.rs", 0);
    let stage = |path: &str| Some(("stage", path.to_owned()));
    for unstaged in [
        &["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"][..],
        &["d.rs", "e.rs"],
        &["src/x.rs", "d.rs", "lib/y.rs", "e.rs"],
    ] {
        for staged in [&[][..], &["s.rs"], &["r.rs", "s.rs", "t.rs"]] {
            assert_eq!(
                panel.space(&changed_files(staged, unstaged)),
                stage("d.rs"),
                "{staged:?} {unstaged:?}"
            );
        }
    }
}

#[test]
fn the_last_file_of_a_folder_hands_the_keyboard_to_the_next_file() {
    let source = changed_files(&[], &["lib/a.rs", "src/b.rs", "z.rs"]);
    let mut panel = PanelKeys::tree();
    panel.focus(&source, ChangeArea::Unstaged, "lib/a.rs", 0);
    let stage = |path: &str| Some(("stage", path.to_owned()));
    assert_eq!(panel.space(&source), stage("lib/a.rs"));
    let source = changed_files(&["lib/a.rs"], &["src/b.rs", "z.rs"]);
    assert_eq!(panel.space(&source), stage("src/b.rs"));
    let source = changed_files(&["lib/a.rs", "src/b.rs"], &["z.rs"]);
    assert_eq!(panel.space(&source), stage("z.rs"));
}

#[test]
fn a_files_commands_answer_its_keys_and_keep_the_keyboard_too() {
    use cosmic::iced::keyboard::{Key, key::Named};

    let source = changed_files(&[], &["a.rs", "b.rs"]);
    let mut panel = PanelKeys::new();
    let discards = |asked: &[SidebarAction], path: &str| {
        matches!(asked, [SidebarAction::RequestDiscard { request, .. }]
            if request.tracked[0].path == repo_path(path))
    };
    panel.focus(&source, ChangeArea::Unstaged, "a.rs", 2);
    for key in [Key::Character(" ".into()), Key::Named(Named::Delete)] {
        let asked = panel.press(&source, key);
        assert!(discards(&asked, "a.rs"), "{asked:?}");
    }
    panel.focus(&source, ChangeArea::Unstaged, "a.rs", 1);
    let asked = panel.press(&source, Key::Named(Named::Delete));
    assert!(discards(&asked, "a.rs"), "{asked:?}");
    assert_eq!(panel.space(&source), Some(("stage", "a.rs".into())));

    // Its commands go while Git has the file, and the keyboard waits on the
    // row for the next file's.
    let mut source = source;
    source.set_mutation(Some(MutationKind::Stage));
    let mut clicks = IndexClicks::default();
    clicks.extend(false, [repo_path("a.rs")]);
    source.set_index_clicks(Some(Arc::new(clicks)));
    assert_eq!(panel.focused(&source).unwrap().mark.control, 0);
    let source = changed_files(&["a.rs"], &["b.rs"]);
    assert_eq!(panel.focused(&source).unwrap().mark.control, 1);
    assert_eq!(panel.space(&source), Some(("stage", "b.rs".into())));
}

#[test]
fn the_keyboard_returns_from_a_dialog_to_the_file_or_the_one_after_it() {
    use cosmic::iced::advanced::widget::operation;

    let source = changed_files(&[], &["a.rs", "b.rs"]);
    let mut panel = PanelKeys::new();
    panel.focus(&source, ChangeArea::Unstaged, "a.rs", 0);
    let ask = |panel: &mut PanelKeys, source: &SourceControlModel| {
        panel.modal_open = true;
        // The dialog's own button takes the keyboard.
        let mut focus = operation::focusable::focus::<()>(discard_cancel_id());
        panel.show(source, Some(&mut focus), &[]);
        assert!(panel.focused(source).is_none());
        assert_eq!(panel.space(source), None);
        panel.modal_open = false;
    };
    ask(&mut panel, &source);
    assert_eq!(panel.space(&source), Some(("stage", "a.rs".into())));

    ask(&mut panel, &source);
    let source = changed_files(&[], &["b.rs"]);
    assert_eq!(panel.space(&source), Some(("stage", "b.rs".into())));
}

/// A comparison gives the keyboard back to the row it was opened from, in
/// each list, scrolled into view, and only in the panel it was opened in.
#[test]
fn a_comparisons_row_takes_the_keyboard_back_in_view() {
    use cosmic::iced::advanced::widget::operation::Outcome;
    use cosmic::iced::futures::{FutureExt, StreamExt};

    let names = (0..40)
        .map(|index| format!("src/f{index:02}.rs"))
        .collect::<Vec<_>>();
    let entries = || {
        names
            .iter()
            .map(|path| crate::repository::DiffEntry {
                path: repo_path(path),
                old_path: None,
                kind: ChangeKind::Modified,
                added_lines: Some(1),
                removed_lines: Some(0),
            })
            .collect::<Vec<_>>()
    };
    let author = CommitIdentity {
        name: "Author".into(),
        email: "author@example.com".into(),
        timestamp: 0,
        offset_minutes: 0,
    };
    let mut source = changed_files(&[], &names.iter().map(String::as_str).collect::<Vec<_>>());
    source.branch_changes =
        BranchChanges::Ready(Arc::new(BranchChangesModel::new(BranchComparison {
            base_ref: ref_name("refs/heads/trunk"),
            base_oid: oid_of(0x22),
            head: oid_of(0x11),
            merge_base: oid_of(0x22),
            entries: entries(),
        })));
    source.commit_changes = Some(CommitChanges {
        commit: CommitRow::new(
            &CommitSummary {
                oid: oid_of(1),
                parents: vec![],
                author: author.clone(),
                committer: author,
                subject: "Change every file".into(),
                body: String::new(),
            },
            &crate::ui_controls::Calendar::now(),
        ),
        visible_files: 200,
        result: Some(Ok(entries())),
    });
    let mut model = panel_model();
    model.source_control = Some(source);
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    let renderer = headless_renderer();
    let panel = Id::new("inspector");
    let back = |state: &SidebarState, within: &Id, scope: &ReviewScope, path: &str| {
        let mut element: Element<'_, SidebarAction> =
            widget::scrollable(git_inspector_panel(&model, state, false).body)
                .id(panel.clone())
                .height(300.0)
                .into();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(380.0, 300.0)),
        );
        let task: cosmic::iced::Task<()> =
            focus_review_row(within.clone(), &main_key(), scope, &repo_path(path));
        let mut actions = cosmic::iced::runtime::task::into_stream(task).unwrap();
        let Some(Some(cosmic::iced::runtime::Action::Widget(mut walk))) =
            actions.next().now_or_never()
        else {
            panic!("it asks the widgets");
        };
        loop {
            element.as_widget_mut().operate(
                &mut tree,
                Layout::new(&node),
                &renderer,
                walk.as_mut(),
            );
            match walk.finish() {
                Outcome::Chain(next) => walk = next,
                _ => break,
            }
        }
        let mut found = MarkedControls::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        found.focused.map(|index| found.controls[index])
    };
    let unstaged = ReviewScope::Changes(ChangeArea::Unstaged);
    let lists = [
        (ChangesTab::Changes, unstaged.clone()),
        (ChangesTab::Branch, ReviewScope::Branch),
        (ChangesTab::History, ReviewScope::Commit(oid_of(1))),
    ];
    for (tab, scope) in &lists {
        state.worktree_view.changes_tab = *tab;
        for path in [&names[0], &names[30], &names[39]] {
            let row = back(&state, &panel, scope, path)
                .unwrap_or_else(|| panic!("{tab:?}: {path} takes the keyboard"));
            assert_eq!(
                row.mark,
                back(&state, &panel, scope, path).unwrap().mark,
                "the row has a name of its own"
            );
            assert_eq!(row.mark.kind, crate::interaction::RowKind::Item);
            assert!(
                row.top >= -0.5 && row.bottom <= row.view + 0.5,
                "{tab:?}: {path} is in view: {row:?}"
            );
        }
        assert_ne!(
            back(&state, &panel, scope, &names[0]).unwrap().mark,
            back(&state, &panel, scope, &names[30]).unwrap().mark
        );
        assert!(
            back(&state, &Id::new("another"), scope, &names[30]).is_none(),
            "{tab:?}: another pane's copy of the list is left alone"
        );
    }

    // What isn't drawn hands over to the folder it is collapsed in, and
    // failing that to its list's heading.
    state.worktree_view.changes_tab = ChangesTab::Changes;
    state.apply(&SidebarAction::ToggleChangeDirectory {
        key: main_key(),
        scope: ChangeTreeScope::Area(ChangeArea::Unstaged),
        path: repo_path("src"),
        innermost: repo_path("src"),
    });
    let kind = |path: &str| back(&state, &panel, &unstaged, path).map(|row| row.mark.kind);
    assert_eq!(kind(&names[30]), Some(crate::interaction::RowKind::Folder));
    assert_eq!(kind("gone.rs"), Some(crate::interaction::RowKind::Heading));
}

#[test]
fn the_focused_file_stays_in_view_as_the_staged_list_grows() {
    let names = (0..40)
        .map(|index| format!("src/f{index:02}.rs"))
        .collect::<Vec<_>>();
    let names = names.iter().map(String::as_str).collect::<Vec<_>>();
    let at = |staged: usize| changed_files(&names[..staged], &names[staged..]);
    let mut panel = PanelKeys::tree();
    panel.height = 420.0;
    let source = at(0);
    panel.focus(&source, ChangeArea::Unstaged, names[0], 0);
    for (staged, name) in names.iter().enumerate() {
        assert_eq!(
            panel.space(&at(staged)),
            Some(("stage", (*name).to_owned()))
        );
        let next = at(staged + 1);
        // One frame moves the keyboard and scrolls, the next lays that out.
        panel.show(&next, None, &[]);
        let row = panel.focused(&next).unwrap();
        // The folder is pinned over the top row's height.
        let covered = if row.mark.kind == crate::interaction::RowKind::Item {
            row.bottom - row.top
        } else {
            0.0
        };
        assert!(
            row.top >= covered - 0.5 && row.bottom <= row.view + 0.5,
            "{staged}: {row:?}"
        );
    }

    // Up through the list again, no row stops under the pinned folder.
    let source = at(0);
    let mut panel = PanelKeys::tree();
    panel.height = 420.0;
    panel.focus(&source, ChangeArea::Unstaged, names[39], 0);
    let in_view = |panel: &mut PanelKeys, source: &SourceControlModel| {
        panel.show(source, None, &[]);
        let row = panel.focused(source).unwrap();
        row.top >= row.bottom - row.top - 0.5 && row.bottom <= row.view + 0.5
    };
    assert!(
        in_view(&mut panel, &source),
        "it was reached from the keyboard"
    );
    for _ in 0..39 {
        panel.press(
            &source,
            cosmic::iced::keyboard::Key::Named(cosmic::iced::keyboard::key::Named::ArrowUp),
        );
        assert!(in_view(&mut panel, &source), "{:?}", panel.focused(&source));
    }

    // Scrolled away from, the row is left where it is as the list changes,
    // but not once a key acts on it.
    panel.focus(&source, ChangeArea::Unstaged, names[39], 0);
    assert!(in_view(&mut panel, &source));
    panel.show(&source, Some(&mut ToTop), &[]);
    assert!(!in_view(&mut panel, &at(1)));
    assert_eq!(panel.space(&at(1)), Some(("stage", names[39].to_owned())));
    assert!(in_view(&mut panel, &at(1)));
}

#[test]
fn rows_take_clicks_behind_a_running_stage_and_show_the_ones_already_made() {
    let mut snapshot = snapshot();
    snapshot.status.entries = ["a.rs", "b.rs"]
        .into_iter()
        .map(|path| {
            changed(
                repo_path(path),
                ChangeArea::Unstaged,
                ChangeKind::Modified,
                None,
            )
        })
        .collect();
    let mut source = SourceControlModel::ready(main_key(), &snapshot);
    let enabled = |source: &SourceControlModel, row: usize| {
        let group = source.group(ChangeArea::Unstaged).unwrap();
        row_commands(source, ChangeArea::Unstaged, &group.rows()[row], false)
            .into_iter()
            .map(|command| command.action.is_some())
            .collect::<Vec<_>>()
    };
    source.set_mutation(Some(MutationKind::Stage));
    assert_eq!(
        enabled(&source, 1),
        [false, false],
        "an owner that queues nothing would lose the click"
    );

    let mut clicks = IndexClicks::default();
    clicks.extend(false, [repo_path("a.rs")]);
    source.set_index_clicks(Some(Arc::new(clicks)));
    assert_eq!(enabled(&source, 0), Vec::<bool>::new());
    assert_eq!(
        enabled(&source, 1),
        [true, false],
        "a discard still waits for the index"
    );
    source.set_mutation(Some(MutationKind::Commit));
    assert_eq!(enabled(&source, 1), [false, false]);

    // Settled, the click stays marked until a read shows what it did, which
    // the next one on another row must not end.
    source.set_mutation(None);
    source.settle_index_clicks();
    source.set_reloading(true);
    assert_eq!(enabled(&source, 0), Vec::<bool>::new());
    source.set_mutation(Some(MutationKind::Stage));
    source.set_index_clicks(Some(Arc::default()));
    assert_eq!(enabled(&source, 0), Vec::<bool>::new());
    source.set_mutation(None);
    let mut read = SourceControlModel::ready(main_key(), &snapshot);
    source.carry_mutation_into(&mut read);
    assert_eq!(enabled(&read, 0), [true, true]);
    source.set_reloading(false);
    source.set_reloading(true);
    assert_eq!(enabled(&source, 0), [true, true]);
}

#[test]
fn amending_offers_the_last_message_and_never_replaces_a_typed_one() {
    let key = main_key();
    let model = panel_model();
    let source = |head: &str| {
        let mut source = SourceControlModel::ready(key.clone(), &snapshot());
        source.head_oid = Some(head.into());
        source
    };
    let amend = |amend| SidebarAction::AmendChanged {
        key: main_key(),
        amend,
    };
    let read = |head: &str, message: &str| SidebarAction::AmendedMessageRead {
        key: main_key(),
        head: head.into(),
        message: Some(message.into()),
    };
    let first = source("1111111111111111111111111111111111111111");
    let second = source("2222222222222222222222222222222222222222");
    let first_head = first.head_oid.as_deref().unwrap();
    let second_head = second.head_oid.as_deref().unwrap();

    let mut state = panel_state(&model);
    assert_eq!(state.wants_amended_message(&first), None);
    state.apply(&amend(true));
    assert_eq!(
        state.wants_amended_message(&first).as_deref(),
        Some(first_head)
    );
    assert_eq!(state.wants_amended_message(&first), None, "asked once");
    state.apply(&read(first_head, "Subject\n\nBody\n\nmore"));
    assert_eq!(state.commit_message(), "Subject\n\nBody\n\nmore");
    assert_eq!(state.commit_draft_for(&key).subject, "Subject");

    // A new last commit brings its own message; the old one would be
    // written over it.
    assert_eq!(
        state.wants_amended_message(&second).as_deref(),
        Some(second_head)
    );
    assert_eq!(state.commit_message(), "");
    state.apply(&read(first_head, "Subject"));
    assert_eq!(state.commit_message(), "", "a late answer is dropped");
    state.apply(&read(second_head, "Second"));
    assert_eq!(state.commit_message(), "Second");
    state.apply(&amend(false));
    assert_eq!(state.commit_message(), "", "unticking takes it back");

    // An edited message is the user's.
    state.apply(&amend(true));
    state.wants_amended_message(&second).unwrap();
    state.apply(&read(second_head, "Second"));
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "Second, better".into(),
    });
    assert_eq!(state.wants_amended_message(&first), None);
    state.apply(&amend(false));
    assert_eq!(state.commit_message(), "Second, better");

    // So is one typed before Amend was ticked, or while the read ran.
    state.apply(&amend(true));
    assert_eq!(state.wants_amended_message(&first), None);
    assert_eq!(state.commit_message(), "Second, better");
    let mut state = panel_state(&model);
    state.apply(&amend(true));
    state.wants_amended_message(&first).unwrap();
    state.apply(&SidebarAction::CommitMessageChanged {
        key,
        message: "mine".into(),
    });
    state.apply(&read(first_head, "Subject"));
    assert_eq!(state.commit_message(), "mine");
}

/// A window saves each checkout's message as it was written, and the one that
/// comes back has it there. What Git wrote is read again instead.
#[test]
fn commit_messages_come_back_for_the_checkout_they_were_written_for() {
    let model = panel_model();
    let mut state = panel_state(&model);
    assert!(state.unsent_commits().is_empty());
    let mut merging = SourceControlModel::ready(main_key(), &snapshot());
    merging.operation = Some(merge_in_progress(Some("Merge branch 'side'")));
    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message(), "Merge branch 'side'");
    assert!(state.unsent_commits().is_empty(), "still Git's own");
    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "Merge side\n\nKeeps both.".into(),
    });
    state.sync_active_worktree(&model, &focus_on(&fix_key()));
    let mut last = SourceControlModel::ready(fix_key(), &snapshot());
    last.head_oid = Some("1".repeat(40).into());
    state.apply(&SidebarAction::AmendChanged {
        key: fix_key(),
        amend: true,
    });
    assert!(state.wants_amended_message(&last).is_some());
    state.apply(&SidebarAction::CommitMessageChanged {
        key: fix_key(),
        message: "Reworded".into(),
    });
    let saved = state.unsent_commits();
    assert_eq!(saved.len(), 2);

    let mut back = SidebarState::default();
    back.restore_unsent_commits(saved.clone());
    back.sync_active_worktree(&model, &focus_on(&main_key()));
    assert_eq!(back.commit_message(), "Merge side\n\nKeeps both.");
    assert_eq!(back.commit_draft_for(&main_key()).subject, "Merge side");
    back.adopt_operation_message(&merging);
    assert_eq!(back.commit_message(), "Merge side\n\nKeeps both.");
    assert_eq!(back.unsent_commits(), saved);

    back.sync_active_worktree(&model, &focus_on(&fix_key()));
    assert_eq!(back.commit_message(), "Reworded");
    assert_eq!(
        back.amended_commit(&fix_key()),
        last.head_oid.as_deref(),
        "it still amends the commit it was written for"
    );
    assert_eq!(back.wants_amended_message(&last), None);
    let revision = back
        .submitted_commit_revision(&fix_key(), "Reworded", true)
        .unwrap();
    back.clear_submitted_commit(&fix_key(), revision);
    assert_eq!(
        back.unsent_commits().into_keys().collect::<Vec<_>>(),
        [main_key().canonical_path]
    );

    // A deleted checkout takes its message along, on screen or not, and
    // leaves the others theirs.
    back.restore_unsent_commits(saved.clone());
    back.forget_worktree(&fix_key().canonical_path);
    assert_eq!(back.commit_message(), "");
    back.forget_worktree(&main_key().canonical_path);
    assert!(back.unsent_commits().is_empty());
}

#[test]
fn a_message_read_to_amend_never_reaches_another_commit() {
    let key = main_key();
    let model = panel_model();
    let mut source = SourceControlModel::ready(key.clone(), &snapshot());
    source.head_oid = Some("1111111111111111111111111111111111111111".into());
    let read = |message: Option<&str>| SidebarAction::AmendedMessageRead {
        key: main_key(),
        head: "1111111111111111111111111111111111111111".into(),
        message: message.map(Into::into),
    };
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::AmendChanged {
        key: key.clone(),
        amend: true,
    });
    assert!(state.wants_amended_message(&source).is_some());
    state.apply(&read(None));
    assert!(
        state.wants_amended_message(&source).is_some(),
        "one that couldn't be read is asked for again"
    );
    state.apply(&read(Some("Last commit")));

    // Words of the user's own stay with the commit they were written for.
    let mut other = source.clone();
    other.head_oid = Some("3333333333333333333333333333333333333333".into());
    let mut written = state.clone();
    written.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "Last commit, better".into(),
    });
    assert_eq!(written.wants_amended_message(&other), None);
    assert_eq!(written.amended_commit(&key), source.head_oid.as_deref());
    assert!(written.amends_another_commit(&other));
    assert!(!written.amends_another_commit(&source));
    for amend in [false, true] {
        written.apply(&SidebarAction::AmendChanged {
            key: key.clone(),
            amend,
        });
    }
    assert_eq!(written.wants_amended_message(&other), None);
    assert_eq!(written.commit_message(), "Last commit, better");
    assert!(!written.amends_another_commit(&other), "ticked again");
    written.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: String::new(),
    });
    assert_eq!(written.wants_amended_message(&other), None, "left empty");

    // The commit itself moves HEAD before it settles the draft.
    let mut committing = source.clone();
    committing.set_mutation(Some(MutationKind::Commit));
    committing.head_oid = Some("2222222222222222222222222222222222222222".into());
    assert_eq!(state.wants_amended_message(&committing), None);
    assert_eq!(state.commit_message(), "Last commit");

    let mut merging = source.clone();
    merging.operation = Some(merge_in_progress(Some("Merge branch 'feature'")));
    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message(), "Merge branch 'feature'");
}

#[test]
fn parked_amend_draft_receives_read_when_no_worktree_is_active() {
    let key = main_key();
    let model = panel_model();
    let mut source = SourceControlModel::ready(key.clone(), &snapshot());
    let head = "1111111111111111111111111111111111111111";
    source.head_oid = Some(head.into());

    let mut state = panel_state(&model);
    state.apply(&SidebarAction::AmendChanged {
        key: key.clone(),
        amend: true,
    });
    assert_eq!(state.wants_amended_message(&source).as_deref(), Some(head));

    // Unbind the active worktree (parking main's amend draft) before the
    // commit message read completes.
    assert!(state.sync_active_worktree(&model, &SidebarFocus::Removed));
    assert_eq!(state.active_worktree(), None);

    state.apply(&SidebarAction::AmendedMessageRead {
        key: key.clone(),
        head: head.into(),
        message: Some("Parked amend message".into()),
    });

    assert!(state.sync_active_worktree(&model, &focus_on(&key)));
    assert_eq!(state.commit_message(), "Parked amend message");
}

#[test]
fn a_group_command_leaves_out_the_rows_already_clicked() {
    let mut snapshot = snapshot();
    snapshot.status.entries = ["a.rs", "b.rs"]
        .map(|path| {
            changed(
                repo_path(path),
                ChangeArea::Unstaged,
                ChangeKind::Deleted,
                None,
            )
        })
        .to_vec();
    let mut source = SourceControlModel::ready(main_key(), &snapshot);
    let stage_all = |source: &SourceControlModel| {
        let action = SidebarAction::ChangeGroup {
            key: main_key(),
            area: ChangeArea::Unstaged,
            command: ChangeGroupCommand::Stage,
        };
        match resolve_group_command(&SidebarState::default(), source, &action) {
            Some(SidebarAction::Stage { selection, .. }) => selection
                .into_iter()
                .map(|selection| selection.path)
                .collect(),
            _ => Vec::new(),
        }
    };
    let clicked = |paths: &[&str]| {
        let mut clicks = IndexClicks::default();
        clicks.extend(false, paths.iter().map(|path| repo_path(path)));
        Some(Arc::new(clicks))
    };
    source.set_mutation(Some(MutationKind::Push));
    source.set_index_clicks(clicked(&["a.rs"]));
    assert_eq!(stage_all(&source), [repo_path("b.rs")]);
    assert_eq!(
        source.pending_index_change(ChangeArea::Unstaged, &repo_path("a.rs")),
        Some("Waiting…"),
        "nothing is staged until the push ends"
    );
    source.set_index_clicks(clicked(&["a.rs", "b.rs"]));
    assert_eq!(stage_all(&source), []);
}

/// A discard of the whole group leaves alone the files the person has just
/// asked to stage, which it would throw away. Their rows say so until Git is
/// read again, after the staging itself has ended.
#[test]
fn a_discard_leaves_out_what_is_being_staged_or_unstaged() {
    let mut source = changed_files(&[], &["a.rs", "b.rs"]);
    let discard = SidebarAction::ChangeGroup {
        key: source.key.clone(),
        area: ChangeArea::Unstaged,
        command: ChangeGroupCommand::Discard,
    };
    let discarded = |source: &SourceControlModel| match resolve_group_command(
        &SidebarState::default(),
        source,
        &discard,
    ) {
        Some(SidebarAction::RequestDiscard { request, .. }) => {
            assert!(!request.confirmed && request.untracked.is_empty());
            request
                .tracked
                .into_iter()
                .map(|selection| selection.path)
                .collect()
        }
        other => {
            assert!(other.is_none(), "{other:?}");
            Vec::new()
        }
    };
    assert_eq!(discarded(&source), [repo_path("a.rs"), repo_path("b.rs")]);

    let click = |source: &mut SourceControlModel, unstage, path: &str| {
        let mut clicks = IndexClicks::default();
        clicks.extend(unstage, [repo_path(path)]);
        source.set_index_clicks(Some(Arc::new(clicks)));
        source.settle_index_clicks();
    };
    click(&mut source, false, "a.rs");
    assert!(!source.busy(), "the staging has ended");
    assert_eq!(discarded(&source), [repo_path("b.rs")]);
    let offered = |source: &SourceControlModel| {
        let group = source.group(ChangeArea::Unstaged).unwrap();
        worktree_panel::group_commands(source, group, false)
            .iter()
            .map(|command| command.action.is_some())
            .collect::<Vec<_>>()
    };
    assert_eq!(offered(&source), [true, true], "one file is left for both");
    click(&mut source, false, "b.rs");
    assert_eq!(discarded(&source), []);
    assert_eq!(offered(&source), [false, false], "nothing is left to do");

    // Partly staged: what was unstaged is back in the file, but this row
    // doesn't show it yet.
    let mut source = changed_files(&["a.rs"], &["a.rs", "b.rs"]);
    let offers_discard = |source: &SourceControlModel| {
        let row = &source.group(ChangeArea::Unstaged).unwrap().rows()[0];
        worktree_panel::row_commands(source, ChangeArea::Unstaged, row, false)
            .iter()
            .any(|command| matches!(command.action, Some(SidebarAction::RequestDiscard { .. })))
    };
    assert!(offers_discard(&source));
    click(&mut source, true, "a.rs");
    assert_eq!(discarded(&source), [repo_path("b.rs")]);
    assert!(!offers_discard(&source));
}

#[test]
fn reports_of_different_operations_each_say_which_they_are() {
    use crate::repository::{MutationFailure, MutationOutcome, PushOutcome};
    let rejected = || MutationFailure::Rejected {
        reason: "gone.rs: no such path".into(),
    };
    let stage = mutation_report(
        MutationOperation::Stage,
        Ok(MutationOutcome::NotApplied {
            failure: rejected(),
        }),
    )
    .unwrap();
    assert!(stage.refused);
    let unknown = push_report(Ok(PushOutcome::OutcomeUnknown {
        failure: rejected(),
    }))
    .unwrap();
    let both = unknown.and(stage.clone()).problem();
    assert_eq!(both.headline, "Couldn't stage changes.");
    assert!(
        both.cause
            .contains("may or may not have reached the remote"),
        "{both:?}"
    );
    let twice = stage.clone().and(stage.clone());
    assert_eq!(twice.problem(), stage.problem());
}

#[test]
fn amending_a_pushed_commit_says_so() {
    let renderer = headless_renderer();
    let warning = |ahead, amend| {
        let mut snapshot = snapshot();
        snapshot.status.tracking = TrackingState::Compared {
            upstream: "refs/remotes/origin/main".into(),
            ahead,
            behind: 0,
        };
        let mut model = panel_model();
        model.source_control = Some(SourceControlModel::ready(main_key(), &snapshot));
        let mut state = panel_state(&model);
        state.worktree_view.changes_tab = ChangesTab::Changes;
        state.apply(&SidebarAction::AmendChanged {
            key: main_key(),
            amend,
        });
        accessible_names(&renderer, git_panel(&model, &state, 380.0, false))
            .iter()
            .any(|name| name.contains("already pushed"))
    };
    assert!(warning(0, true));
    assert!(!warning(0, false));
    assert!(!warning(1, true));
}

#[test]
fn project_reorder_preserves_new_projects_and_handles_forward_moves() {
    let projects = (1..=4)
        .map(|id| {
            let mut entry = project();
            entry.id = project_id(id);
            entry
        })
        .collect();
    let mut model = SidebarModel::ready(SidebarMode::Expanded, projects);
    model.apply_project_order(&[project_id(3), project_id(1)]);
    let ids = |model: &SidebarModel| {
        model
            .projects
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&model),
        vec![project_id(3), project_id(1), project_id(2), project_id(4)]
    );
    assert!(model.reorder_project(project_id(3), Some(project_id(4))));
    assert_eq!(
        ids(&model),
        vec![project_id(1), project_id(2), project_id(3), project_id(4)]
    );
    assert!(!model.reorder_project(project_id(3), Some(project_id(3))));
    assert!(!model.reorder_project(project_id(3), Some(project_id(99))));
    assert!(model.reorder_project(project_id(1), None));
    assert_eq!(
        ids(&model),
        vec![project_id(2), project_id(3), project_id(4), project_id(1)]
    );
}

/// The widget identities of the controls an element renders, in tree
/// order.
///
/// Collects named controls for collision detection and focus routing.
fn control_ids(element: &Element<'_, SidebarAction>) -> Vec<String> {
    fn collect(tree: &Tree, ids: &mut Vec<String>) {
        ids.extend(tree.id.as_ref().map(ToString::to_string));
        for child in &tree.children {
            collect(child, ids);
        }
    }

    let mut ids = Vec::new();
    collect(&Tree::new(element), &mut ids);
    ids
}

#[test]
fn file_menu_opens_for_every_row_unless_blocked() {
    use cosmic::iced::{
        Event, Point, Rectangle, Vector,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let key = main_key();
    let rows = file_rows(&[repo_path("src/main.rs")]);
    let configured_editors = [SidebarEditor {
        id: "editor".into(),
        name: "External editor".into(),
        icon: "text-editor-symbolic".into(),
    }];
    for file_management in [false, true] {
        for blocked in [false, true] {
            for editors in [&[][..], &configured_editors[..]] {
                for row in &rows {
                    let content = cosmic::iced::widget::Space::new()
                        .width(240)
                        .height(32)
                        .into();
                    let mut element = file_context_controls(
                        content,
                        &key,
                        row,
                        FileMenus {
                            editors,
                            file_management,
                            device: None,
                        },
                        blocked,
                    );
                    let mut tree = Tree::new(&element);
                    let viewport = Rectangle::with_size(Size::new(240.0, 32.0));
                    let node = element.as_widget_mut().layout(
                        &mut tree,
                        &renderer,
                        &layout::Limits::new(Size::ZERO, viewport.size()),
                    );
                    let mut messages = Vec::new();
                    for event in [
                        mouse::Event::ButtonPressed(mouse::Button::Right),
                        mouse::Event::ButtonReleased(mouse::Button::Right),
                    ] {
                        element.as_widget_mut().update(
                            &mut tree,
                            &Event::Mouse(event),
                            Layout::new(&node),
                            mouse::Cursor::Available(Point::new(40.0, 16.0)),
                            &renderer,
                            &mut clipboard::Null,
                            &mut Shell::new(&mut messages),
                            &viewport,
                        );
                    }
                    let opens = element
                        .as_widget_mut()
                        .overlay(
                            &mut tree,
                            Layout::new(&node),
                            &renderer,
                            &viewport,
                            Vector::ZERO,
                        )
                        .is_some();
                    assert_eq!(
                        opens,
                        !blocked,
                        "file_management={file_management}, blocked={blocked}, directory={}, editors={}",
                        row.directory,
                        editors.len(),
                    );
                }
            }
        }
    }
}

#[test]
fn copying_a_path_needs_neither_file_management_nor_a_file() {
    let commands = |directory, file_management| {
        file_commands(
            directory,
            FileMenus {
                editors: &[],
                file_management,
                device: None,
            },
        )
        .map(|(_, _, command)| command)
        .collect::<Vec<_>>()
    };
    for directory in [false, true] {
        assert_eq!(
            commands(directory, false),
            vec![
                FileCommand::CopyPath,
                FileCommand::CopyRelativePath,
                FileCommand::RevealInFileManager
            ],
            "a clipboard write is not a working-tree mutation (directory={directory})"
        );
    }
    assert_eq!(
        commands(true, true),
        vec![
            FileCommand::Rename,
            FileCommand::CopyPath,
            FileCommand::CopyRelativePath,
            FileCommand::RevealInFileManager,
            FileCommand::Delete,
        ],
        "a directory is renamed and deleted like a file, but not duplicated"
    );
    assert_eq!(
        commands(false, true),
        vec![
            FileCommand::Rename,
            FileCommand::CopyFile,
            FileCommand::CopyPath,
            FileCommand::CopyRelativePath,
            FileCommand::RevealInFileManager,
            FileCommand::Delete,
        ],
    );
}

#[test]
fn only_a_managed_folder_row_offers_new_files_and_folders() {
    let menus = |file_management| FileMenus {
        editors: &[],
        file_management,
        device: None,
    };
    assert_eq!(
        new_entry_commands(true, menus(true))
            .map(|(label, _, directory)| (label, directory))
            .collect::<Vec<_>>(),
        vec![("New file…", false), ("New folder…", true)],
    );
    for (directory, file_management) in [(false, true), (true, false), (false, false)] {
        assert_eq!(
            new_entry_commands(directory, menus(file_management)).count(),
            0,
            "directory={directory} file_management={file_management}"
        );
    }
}

#[test]
fn f2_and_delete_on_a_managed_row_rename_and_delete_it() {
    use cosmic::iced::keyboard::{self, Key, Modifiers, key::Named};
    let press = |named, modifiers| keyboard::Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let menus = |file_management| FileMenus {
        editors: &[],
        file_management,
        device: None,
    };
    assert_eq!(
        file_row_key(&press(Named::F2, Modifiers::empty()), menus(true)),
        Some(FileCommand::Rename)
    );
    assert_eq!(
        file_row_key(&press(Named::Delete, Modifiers::empty()), menus(true)),
        Some(FileCommand::Delete)
    );
    assert_eq!(
        file_row_key(&press(Named::Delete, Modifiers::SHIFT), menus(true)),
        None,
        "a modified key is someone else's shortcut"
    );
    assert_eq!(
        file_row_key(&press(Named::Enter, Modifiers::empty()), menus(true)),
        None
    );
    assert_eq!(
        file_row_key(&press(Named::Delete, Modifiers::empty()), menus(false)),
        None,
        "a host that doesn't manage files has nothing to delete"
    );
}

#[test]
fn a_device_file_menu_offers_its_own_browser_rather_than_this_computers_file_manager() {
    let mut model = SidebarModel {
        device: Some("amd".into()),
        file_management: true,
        ..SidebarModel::ready(SidebarMode::Expanded, Vec::new())
    };
    model.external_editors.push(SidebarEditor {
        id: "code".into(),
        name: "Code".into(),
        icon: "code".into(),
    });
    let menus = FileMenus::of(&model);
    assert_eq!(menus.editors.len(), 1, "one that reaches the device");
    let commands = file_commands(false, menus).collect::<Vec<_>>();
    assert_eq!(
        commands
            .iter()
            .map(|(label, _, command)| (label.as_str(), *command))
            .collect::<Vec<_>>(),
        vec![
            ("Copy path", FileCommand::CopyPath),
            ("Copy relative path", FileCommand::CopyRelativePath),
            ("Browse folder on amd", FileCommand::RevealInFileManager),
        ],
        "a device's files are neither renamed here nor revealed in this computer's file manager"
    );
    model.device = None;
    let local = FileMenus::of(&model);
    assert_eq!(local.editors.len(), 1);
    assert!(
        file_commands(false, local).any(|(label, _, command)| label == "Show in file manager"
            && command == FileCommand::RevealInFileManager)
    );
}

/// The main checkout can't be deleted; a selection deletes its other rows.
#[test]
fn the_main_checkout_offers_no_deletion() {
    let deletes = |primary, selected| {
        project_menu_commands(
            project_id(1),
            Some(WorktreeId::from_uuid(Uuid::from_u128(2))),
            true,
            GitHubOffer::Ready,
            ProjectMenus {
                primary,
                ..ProjectMenus::default()
            },
            Some(selected),
        )
        .iter()
        .any(|(_, _, command)| *command == ProjectCommand::Delete)
    };
    assert!(deletes(false, 1));
    assert!(!deletes(true, 1));
    assert!(deletes(true, 2));
}

/// A checkout of a project that could not be read offers only what needs
/// neither the checkout nor its repository.
#[test]
fn an_unreadable_projects_checkout_offers_only_what_can_work() {
    let editors = [SidebarEditor {
        id: "code".into(),
        name: "Code".into(),
        icon: "code".into(),
    }];
    let offered = |selected, selected_undeletable| {
        project_menu_commands(
            project_id(1),
            Some(WorktreeId::from_uuid(Uuid::from_u128(2))),
            true,
            GitHubOffer::Ready,
            ProjectMenus {
                editors: &editors,
                device: None,
                primary: false,
                unreadable: true,
                selected_undeletable,
                known_pull_request: false,
                unborn: false,
                steward: true,
                pull_requests: None,
            },
            Some(selected),
        )
        .into_iter()
        .map(|(label, _, command)| (label, command))
        .collect::<Vec<_>>()
    };
    for selected_undeletable in [0, 1] {
        assert_eq!(
            offered(1, selected_undeletable),
            [
                ("Copy path".to_owned(), ProjectCommand::CopyPath),
                ("Copy branch".to_owned(), ProjectCommand::CopyBranch),
            ]
        );
    }
    // A selection deletes those of its rows that can go, and counts no other.
    for (selected, label) in [(2, "Delete 1 worktree…"), (3, "Delete 2 worktrees…")] {
        assert_eq!(
            offered(selected, 1),
            [(label.to_owned(), ProjectCommand::Delete)]
        );
    }
    assert!(offered(2, 2).is_empty());
}

/// A selection's checkouts count as staying only while their own project
/// can't be read or as its main one, and a selection with nothing to delete
/// opens no menu.
#[test]
fn a_selection_counts_the_checkouts_that_stay() {
    let mut healthy = project();
    healthy.worktrees[0].path = healthy.primary_worktree().to_path_buf();
    let mut gone = SidebarProject::new(
        project_id(2),
        RepositoryId(Uuid::from_u128(11)),
        "Gone".into(),
        "/repo/gone".into(),
        vec![worktree(4, "one", false), worktree(5, "two", false)],
        Vec::new(),
    );
    gone.unreachable = Some("No folder found at /repo/gone".into());
    // An open pane keeps what it last read listed.
    gone.panes.push(SidebarCard::new(
        CardId::from_uuid(Uuid::from_u128(93)),
        "Fix login".into(),
        false,
        None,
        AttentionSummary::default(),
    ));
    let row = |project: &SidebarProject, index: usize| {
        SelectionRow::Worktree(project.id, project.worktrees[index].id)
    };
    let (mixed, all_gone, with_main) = (
        [row(&healthy, 1), row(&gone, 0)],
        [row(&gone, 0), row(&gone, 1)],
        [row(&healthy, 0), row(&healthy, 1)],
    );
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![healthy, gone.clone()]);
    for (rows, undeletable, deletes) in
        [(mixed, 1, true), (all_gone, 2, false), (with_main, 1, true)]
    {
        let mut state = expanded_worktree_state();
        for row in rows {
            state.select_rows(row, SelectionIntent::Toggle, &rows);
        }
        let listed = filtered_projects(&model, &state, false);
        for project in &listed {
            assert_eq!(project.menus.selected_undeletable, undeletable);
        }
        let menu = || {
            context_controls(
                widget::Space::new().width(900).height(900),
                gone.id,
                Some(gone.worktrees[0].id),
                false,
                true,
                true,
                GitHubOffer::Ready,
                ProjectMenus {
                    unreadable: true,
                    ..listed[0].menus
                },
                state.nav.rows.group_size(rows[1]),
                RowOffers::default(),
            )
        };
        let label = "Delete 1 worktree…";
        assert_eq!(
            chosen_in_menu(menu(), label).and_then(|sent| sent.last().cloned()),
            deletes.then_some(SidebarAction::DeleteSelectedRows),
        );
    }
}

/// What the last read found of a checkout is not said as current once its
/// project can't be read, on its row or for the rail's chip.
#[test]
fn an_unreadable_projects_checkout_states_no_old_changes_or_pull_request() {
    let renderer = headless_renderer();
    let mut entry = project();
    let dirty = entry.worktrees[1].chrome.dirty_badge.clone();
    let dirty = dirty.expect("the checkout had changes").into_string();
    let chip = |entry: &SidebarProject| {
        let nav = SidebarState::default().nav;
        accessible_names(
            &renderer,
            compact_project_identity(entry, false, false, &nav, None, None),
        )
        .join("\n")
    };
    let row = &entry.worktrees[1];
    let state = WorktreeRowState {
        attention: AttentionSummary {
            working: 1,
            ..AttentionSummary::default()
        },
        ..WorktreeRowState::default()
    };
    let read = worktree_accessible_name(row, false, false, &state);
    for old in [dirty.as_str(), "pull request #42"] {
        assert!(read.contains(old), "{read}");
        assert!(row.chrome.tooltip.contains(old), "{}", row.chrome.tooltip);
    }
    assert!(chip(&entry).contains(&dirty));

    let news = state.attention.description();
    assert_eq!(
        worktree_accessible_name(row, false, true, &state),
        format!("Open worktree fix-sidebar, fix-sidebar, unavailable, no open panes, {news}")
    );
    assert_eq!(
        row.unavailable_tooltip(),
        format!("fix-sidebar\nBranch: fix-sidebar\n{}", row.path.display())
    );
    entry.unreachable = Some("No folder found at /repo/cagents".into());
    let chip = chip(&entry);
    assert!(chip.contains("fix-sidebar"), "{chip}");
    for old in [dirty.as_str(), "no changes"] {
        assert!(!chip.contains(old), "{chip}");
    }
}

/// Its row says it is unavailable and offers no deletion, but still opens the
/// panes in it.
#[test]
fn an_unreadable_projects_checkout_row_only_opens() {
    let renderer = headless_renderer();
    let mut entry = project();
    let mut merged = entry.pull_requests[0].clone();
    merged.state = Some(WorktreePullRequestState::Merged);
    entry.worktrees[1].set_pull_request(merged);
    let row = |entry: &SidebarProject, compact| {
        worktree_view(
            entry,
            &entry.worktrees[1],
            false,
            None,
            false,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            WorktreeRowState::default(),
            compact,
            Some(1),
            "",
            true,
        )
    };
    let delete = SidebarAction::ProjectCommand {
        project_id: entry.id,
        worktree_id: Some(entry.worktrees[1].id),
        command: ProjectCommand::Delete,
    };
    let open = row_open(navigation::Current::Worktree(&entry, &entry.worktrees[1]));
    let says_so = |entry: &SidebarProject| {
        accessible_names(&renderer, row(entry, false))
            .iter()
            .any(|name| name.contains(", unavailable"))
    };
    assert!(frame_enter_presses(&renderer, row(&entry, false)).contains(&delete));
    assert!(!says_so(&entry));

    entry.unreachable = Some("No folder found at /repo/cagents".into());
    assert!(says_so(&entry));
    for compact in [false, true] {
        assert_eq!(
            frame_enter_presses(&renderer, row(&entry, compact)),
            [open.clone()],
            "compact {compact}"
        );
    }
}

#[test]
fn a_worktrees_menu_offers_to_steward_its_work_where_there_is_a_queue() {
    use crate::candidates::steward::Mode;
    let worktree = Some(WorktreeId::from_uuid(Uuid::from_u128(2)));
    let offered = |worktree, git, steward, primary, selected| {
        project_menu_commands(
            project_id(1),
            worktree,
            git,
            GitHubOffer::Ready,
            ProjectMenus {
                primary,
                steward,
                ..ProjectMenus::default()
            },
            Some(selected),
        )
        .into_iter()
        .filter_map(|(label, _, command)| match command {
            ProjectCommand::Steward(mode) => Some((label, mode)),
            _ => None,
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(
        offered(worktree, true, true, false, 1),
        [
            ("Steward".to_owned(), Mode::Soft),
            ("Steward and merge".to_owned(), Mode::Merge),
        ]
    );
    assert!(
        offered(worktree, true, false, false, 1).is_empty(),
        "no queue"
    );
    assert!(
        offered(worktree, true, true, true, 1).is_empty(),
        "main checkout"
    );
    assert!(
        offered(worktree, false, true, false, 1).is_empty(),
        "no Git"
    );
    assert!(offered(None, true, true, false, 1).is_empty(), "a project");
    assert!(
        offered(worktree, true, true, false, 2).is_empty(),
        "several"
    );
}

#[test]
fn a_projects_menu_opens_its_pull_requests_and_counts_those_to_review() {
    let worktree = Some(WorktreeId::from_uuid(Uuid::from_u128(2)));
    let offered = |worktree, pull_requests, selected| {
        project_menu_commands(
            project_id(1),
            worktree,
            true,
            GitHubOffer::Ready,
            ProjectMenus {
                pull_requests,
                ..ProjectMenus::default()
            },
            Some(selected),
        )
        .into_iter()
        .find(|(_, _, command)| *command == ProjectCommand::PullRequests)
        .map(|(label, ..)| label)
    };
    assert_eq!(offered(None, Some(0), 1).as_deref(), Some("Pull requests"));
    assert_eq!(
        offered(None, Some(2), 1).as_deref(),
        Some("Pull requests, 2 to review")
    );
    assert_eq!(offered(None, None, 1), None, "no list to open");
    assert_eq!(offered(worktree, Some(2), 1), None, "a worktree");
    assert_eq!(offered(None, Some(2), 2), None, "several");
}

/// The row's menu follows the reviews the project waits for, though the row
/// itself shows none of them.
#[test]
fn a_projects_row_is_drawn_again_when_the_reviews_it_waits_for_change() {
    let waiting = |numbers: &[u64]| {
        let mut project = project();
        project.github_ready = true;
        let pull_requests = numbers
            .iter()
            .map(|number| {
                let mut row = SidebarPullRequest::new(
                    project.id,
                    *number,
                    format!("Change {number}"),
                    Url::parse(&format!("https://github.com/example/cagents/pull/{number}"))
                        .unwrap(),
                    format!("change-{number}"),
                    None,
                    false,
                    CheckStatus::Pending,
                );
                row.needs_review = true;
                row
            })
            .collect();
        project.replace_pull_requests(pull_requests);
        project
    };
    let menu = |project: &SidebarProject| {
        let model = SidebarModel::ready(SidebarMode::Expanded, vec![project.clone()]);
        let state = SidebarState::default();
        let projects = filtered_projects(&model, &state, false);
        let row = widget::Space::new().width(900).height(900).into();
        let label = match project.reviews_requested() {
            0 => "Pull requests".to_owned(),
            count => format!("Pull requests, {count} to review"),
        };
        chosen_in_menu(
            super::project_list::project_menu(row, &projects[0], false),
            &label,
        )
    };
    let opens = Some(vec![SidebarAction::ProjectCommand {
        project_id: project_id(1),
        worktree_id: None,
        command: ProjectCommand::PullRequests,
    }]);

    let (none, one, two) = (waiting(&[]), waiting(&[31]), waiting(&[31, 32]));
    assert_eq!(two.reviews_requested(), 2);
    for project in [&none, &one, &two] {
        assert_eq!(menu(project), opens);
    }
    assert!(two.draws_as(&two.clone(), false));
    assert!(!one.draws_as(&two, false));

    let mut unknown = two;
    unknown.github_ready = false;
    assert_eq!(menu(&unknown), None, "GitHub doesn't know its repository");
}

#[test]
fn device_window_menus_offer_github_actions_when_the_device_is_ready() {
    let editors = [SidebarEditor {
        id: "code".into(),
        name: "Code".into(),
        icon: "code".into(),
    }];
    let worktree = Some(WorktreeId::from_uuid(Uuid::from_u128(2)));
    let labels = |worktree_id, github, device| {
        project_menu_commands(
            project_id(1),
            worktree_id,
            true,
            github,
            ProjectMenus {
                editors: &editors,
                device,
                primary: false,
                unreadable: false,
                selected_undeletable: 0,
                known_pull_request: false,
                unborn: false,
                steward: false,
                pull_requests: None,
            },
            Some(1),
        )
        .into_iter()
        .map(|(label, _, command)| (label, command))
        .collect::<Vec<_>>()
    };
    let local = labels(worktree, GitHubOffer::Ready, None);
    for command in [
        ProjectCommand::NewWorktreeFromBranch,
        ProjectCommand::PullRequest,
        ProjectCommand::RepositoryUrl,
        ProjectCommand::OpenEditor("code".into()),
    ] {
        assert!(
            local.iter().any(|(_, listed)| *listed == command),
            "{command:?}"
        );
    }
    assert!(local.contains(&("Show in file manager".into(), ProjectCommand::Reveal)));
    assert!(local.contains(&(
        "Open in Code".into(),
        ProjectCommand::OpenEditor("code".into())
    )));
    for github in [
        GitHubOffer::Absent,
        GitHubOffer::Refused("Sign in with gh auth login"),
        GitHubOffer::Ready,
    ] {
        for row in [worktree, None] {
            let device = labels(row, github, Some("amd"));
            let offers = |command| device.iter().any(|(_, listed)| *listed == command);
            assert!(
                device.contains(&("Browse files on amd".into(), ProjectCommand::Reveal)),
                "{device:?}"
            );
            assert_eq!(offers(ProjectCommand::NewWorktreeFromBranch), row.is_some());
            assert_eq!(
                offers(ProjectCommand::PullRequest),
                github != GitHubOffer::Absent && row.is_some(),
                "{device:?}"
            );
            assert_eq!(
                offers(ProjectCommand::RepositoryUrl),
                github == GitHubOffer::Ready,
                "{device:?}"
            );
            assert!(
                offers(ProjectCommand::OpenEditor("code".into())),
                "{device:?}"
            );
        }
    }
}

/// What choosing `label` in the menu a right click opens on `element` sends,
/// or `None` where the click opens no menu or one without it.
fn chosen_in_menu(
    mut element: Element<'_, SidebarAction>,
    label: &str,
) -> Option<Vec<SidebarAction>> {
    use cosmic::iced::{
        Event, Rectangle, Vector,
        advanced::{Shell, clipboard, widget::Operation},
        mouse,
    };
    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(900.0, 900.0));
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let mut messages = Vec::new();
    let anchor = mouse::Cursor::Available(Layout::new(&node).bounds().center());
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
        Layout::new(&node),
        anchor,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    let mut popup = element.as_widget_mut().overlay(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &viewport,
        Vector::ZERO,
    )?;
    let popup_node = popup.as_overlay_mut().layout(&renderer, viewport.size());
    popup.as_overlay_mut().update(
        &Event::Window(cosmic::iced::window::Event::RedrawRequested(
            std::time::Instant::now(),
        )),
        Layout::new(&popup_node),
        anchor,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
    );
    let popup_node = popup.as_overlay_mut().layout(&renderer, viewport.size());
    #[derive(Default)]
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let mut texts = Texts::default();
    popup
        .as_overlay_mut()
        .operate(Layout::new(&popup_node), &renderer, &mut texts);
    let entry = texts.0.iter().find(|(text, _)| text == label)?.1;
    assert!(viewport.contains(entry.center()));
    for event in [
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ] {
        popup.as_overlay_mut().update(
            &Event::Mouse(event),
            Layout::new(&popup_node),
            mouse::Cursor::Available(entry.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
        );
    }
    Some(messages)
}

/// A project on GitHub keeps its pull request entry while GitHub's tool is
/// missing or signed out: greyed, with what to do about it, on which device.
#[test]
fn a_refused_pull_request_entry_says_why_and_sends_nothing() {
    const PULL_REQUEST: &str = "Open or create pull request…";
    const REASON: &str = "Sign in with gh auth login";
    let (project, worktree) = (project_id(17), worktree(1, "feature", false).id);
    let checkout = |has_branch, github, device, known_pull_request| {
        context_controls(
            widget::Space::new().width(900).height(900),
            project,
            Some(worktree),
            false,
            true,
            has_branch,
            github,
            ProjectMenus {
                device,
                known_pull_request,
                ..ProjectMenus::default()
            },
            Some(1),
            RowOffers::default(),
        )
    };
    let refused = GitHubOffer::Refused(REASON);
    for (device, reason) in [
        (None, REASON.to_owned()),
        (Some("amd"), format!("On amd: {REASON}")),
    ] {
        for text in [PULL_REQUEST, &reason] {
            assert_eq!(
                chosen_in_menu(checkout(true, refused, device, false), text),
                Some(Vec::new()),
                "{text}"
            );
        }
    }
    // A checkout without a branch has its own reason.
    assert_eq!(
        chosen_in_menu(checkout(false, refused, None, false), REASON),
        None
    );
    assert_eq!(
        chosen_in_menu(
            checkout(true, GitHubOffer::Absent, None, false),
            PULL_REQUEST
        ),
        None
    );
    // A pull request already known opens whatever became of gh.
    for (github, known) in [(GitHubOffer::Ready, false), (refused, true)] {
        assert_eq!(
            chosen_in_menu(checkout(true, github, None, known), PULL_REQUEST),
            Some(vec![SidebarAction::ProjectCommand {
                project_id: project,
                worktree_id: Some(worktree),
                command: ProjectCommand::PullRequest,
            }]),
            "{github:?}"
        );
    }
}

/// An unborn branch has no commits to start a worktree from, so that entry is
/// greyed with what makes it usable while Copy branch stays enabled, even when
/// a remote is configured (fetching does not give an unborn `HEAD` branch a
/// commit). A normal branch whose status has not arrived yet is never treated
/// as unborn.
#[test]
fn an_unborn_branch_disables_new_worktree_from_this_branch_with_a_reason() {
    const NEW_WORKTREE: &str = "New worktree from this branch…";
    const REASON: &str = "Commit something first";
    let record = WorktreeRecord {
        id: WorktreeId::from_uuid(Uuid::from_u128(19)),
        path: PathBuf::from("/repo"),
        created_at_unix_ms: None,
        head_oid: None,
        branch: Some("refs/heads/main".into()),
        detached: false,
        bare: false,
        lock: Default::default(),
        prunable_reason: None,
    };
    let loading = SidebarWorktree::from_repository(&record, None);
    assert!(
        !loading.unborn,
        "missing status must not assume an unborn branch"
    );

    let unborn_status = StatusSnapshot {
        head: HeadState::Unborn {
            branch: Some("main".into()),
        },
        ..StatusSnapshot::default()
    };
    let mut row = SidebarWorktree::from_repository(&record, Some(&unborn_status));
    assert!(row.unborn);
    assert!(row.shows_status(&unborn_status));

    let committed_status = StatusSnapshot {
        head: HeadState::Branch {
            name: "main".into(),
            oid: "a".repeat(40),
        },
        ..StatusSnapshot::default()
    };
    assert!(
        !row.shows_status(&committed_status),
        "leaving unborn state must not be skipped as an unchanged status"
    );
    row.apply_status(&committed_status);
    assert!(!row.unborn);

    let project = project_id(17);
    let checkout = |has_branch, unborn, github| {
        context_controls(
            widget::Space::new().width(900).height(900),
            project,
            Some(record.id),
            false,
            true,
            has_branch,
            github,
            ProjectMenus {
                unborn,
                ..ProjectMenus::default()
            },
            Some(1),
            RowOffers::default(),
        )
    };
    for github in [GitHubOffer::Absent, GitHubOffer::Ready] {
        for text in [NEW_WORKTREE, REASON] {
            assert_eq!(
                chosen_in_menu(checkout(true, true, github), text),
                Some(Vec::new()),
                "{github:?}: {text}"
            );
        }
    }
    assert_eq!(
        chosen_in_menu(checkout(true, true, GitHubOffer::Ready), "Copy branch"),
        Some(vec![SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id: Some(record.id),
            command: ProjectCommand::CopyBranch,
        }])
    );
    assert_eq!(
        chosen_in_menu(checkout(true, false, GitHubOffer::Absent), REASON),
        None
    );
    assert_eq!(
        chosen_in_menu(checkout(true, false, GitHubOffer::Ready), NEW_WORKTREE),
        Some(vec![SidebarAction::ProjectCommand {
            project_id: project,
            worktree_id: Some(record.id),
            command: ProjectCommand::NewWorktreeFromBranch,
        }])
    );
    assert_eq!(
        chosen_in_menu(checkout(false, true, GitHubOffer::Absent), REASON),
        None
    );
}

#[test]
fn project_menu_renders_copy_path_and_dispatches_its_original_project() {
    let element = context_controls(
        widget::Space::new().width(900).height(900),
        project_id(17),
        None,
        false,
        true,
        true,
        GitHubOffer::Absent,
        ProjectMenus::default(),
        Some(1),
        RowOffers::default(),
    );
    assert_eq!(
        chosen_in_menu(element, "Copy path").expect("project root offers Copy path"),
        [SidebarAction::ProjectCommand {
            project_id: project_id(17),
            worktree_id: None,
            command: ProjectCommand::CopyPath
        }]
    );
}

#[test]
fn context_menu_preserves_child_cursors_and_primary_clicks() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let content = widget::row::with_children(vec![
        button::custom(design::body("Open"))
            .width(80)
            .height(32)
            .on_press(SidebarAction::OpenRepositoryPicker)
            .into(),
        button::custom(design::body("Disabled"))
            .width(80)
            .height(32)
            .into(),
        cosmic::iced::widget::Space::new()
            .width(80)
            .height(32)
            .into(),
    ]);
    let mut element = context_controls(
        content,
        project_id(1),
        None,
        false,
        true,
        true,
        GitHubOffer::Absent,
        ProjectMenus::default(),
        Some(1),
        RowOffers::default(),
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(240.0, 32.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    for (x, expected) in [
        (40.0, mouse::Interaction::Pointer),
        (120.0, mouse::Interaction::None),
        (200.0, mouse::Interaction::None),
    ] {
        assert_eq!(
            element.as_widget().mouse_interaction(
                &tree,
                Layout::new(&node),
                mouse::Cursor::Available(Point::new(x, 16.0)),
                &viewport,
                &renderer,
            ),
            expected,
        );
    }
    let mut messages = Vec::new();
    for event in [
        mouse::Event::ButtonPressed(mouse::Button::Left),
        mouse::Event::ButtonReleased(mouse::Button::Left),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(40.0, 16.0)),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert_eq!(messages, vec![SidebarAction::OpenRepositoryPicker]);
}

#[test]
fn cached_sidebar_project_submenu_opens_over_expanded_rows_at_label_and_arrow() {
    use cosmic::iced::{
        Event, Point,
        advanced::{clipboard, mouse, renderer::Style, widget::Operation},
        runtime::{UserInterface, user_interface::Cache},
    };

    #[derive(Default)]
    struct Probe {
        texts: Vec<(String, Rectangle)>,
        controls: Vec<(Option<Id>, Rectangle)>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
            self.texts.push((text.to_owned(), bounds));
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            self.controls.push((id.cloned(), bounds));
        }
    }
    fn frame(
        model: &SidebarModel,
        state: &SidebarState,
        cache: &mut Cache,
        renderer: &mut cosmic::Renderer,
        events: &[Event],
        cursor: Point,
    ) -> (Vec<SidebarAction>, Probe) {
        let shortcuts = crate::settings::KeyboardShortcuts::default();
        let sidebar = view_in_window(
            model,
            state,
            SidebarMode::Expanded,
            260.0,
            false,
            &shortcuts,
            WindowCorner::default(),
        );
        let mut ui = UserInterface::build(
            widget::row::with_children(vec![
                sidebar,
                cosmic::iced::widget::Space::new()
                    .width(Length::Fill)
                    .into(),
            ]),
            Size::new(1400.0, 900.0),
            std::mem::take(cache),
            renderer,
        );
        let mut messages = Vec::new();
        let cursor = mouse::Cursor::Available(cursor);
        ui.update(
            events,
            cursor,
            renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        ui.draw(renderer, &cosmic::Theme::dark(), &Style::default(), cursor);
        let mut probe = Probe::default();
        ui.operate(renderer, &mut probe);
        *cache = ui.into_cache();
        (messages, probe)
    }

    let mut project = display_project();
    project.worktrees.extend([
        worktree(30, "feature-search", false),
        worktree(31, "docs-refresh", false),
    ]);
    project.channels.push(SidebarChannel::new(
        ChannelId::new(),
        "Project roadmap".into(),
        false,
        None,
        false,
        0,
        true,
        3,
    ));
    let project_id = project.id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project]);
    let mut renderer = headless_renderer();
    for mode in [
        crate::settings::SidebarWorktrees::Grouped,
        crate::settings::SidebarWorktrees::Hidden,
    ] {
        for over_arrow in [false, true] {
            let case = format!("{mode:?}, arrow {over_arrow}");
            let mut state = SidebarState::default();
            state.set_sidebar_worktrees(mode);
            state.apply(&SidebarAction::ToggleWorktrees(project_id));
            state.set_channel_selected(true);
            let mut cache = Cache::new();
            let (_, probe) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[],
                Point::ORIGIN,
            );
            let header = probe
                .controls
                .iter()
                .find(|(id, _)| {
                    id.as_ref() == Some(&selection_row_focus_id(SelectionRow::Project(project_id)))
                })
                .expect("project header is mounted")
                .1;
            let anchor = Point::new(70.0, header.center_y());
            let (mut messages, _) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                ],
                anchor,
            );
            let (next, probe) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[Event::Window(cosmic::iced::window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                anchor,
            );
            messages.extend(next);
            let label = probe
                .texts
                .iter()
                .find(|(text, _)| text == "Worktrees in the sidebar")
                .unwrap_or_else(|| panic!("{case}: project menu missing: {:?}", probe.texts))
                .1;
            let folder = probe
                .controls
                .iter()
                .filter(|(_, bounds)| bounds.contains(label.center()))
                .max_by(|(_, left), (_, right)| left.x.total_cmp(&right.x))
                .expect("native folder button bounds")
                .1;
            let pointer = if over_arrow {
                Point::new(folder.x + folder.width - 24.0, folder.center_y())
            } else {
                label.center()
            };
            let (next, _) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[Event::Mouse(mouse::Event::CursorMoved {
                    position: pointer,
                })],
                pointer,
            );
            messages.extend(next);
            let (next, probe) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[Event::Window(cosmic::iced::window::Event::RedrawRequested(
                    std::time::Instant::now(),
                ))],
                pointer,
            );
            messages.extend(next);
            let hidden = probe
                .texts
                .iter()
                .find(|(text, _)| text == "Hidden")
                .unwrap_or_else(|| {
                    panic!(
                        "{case}: pointer {pointer:?} did not open submenu: {:?}",
                        probe.texts
                    )
                })
                .1
                .center();
            // While the default hides them, the submenu leads with showing
            // them, as well as the menu beside New worktree: a mode chosen
            // there applies only once they show.
            let show_entries = probe
                .texts
                .iter()
                .filter(|(text, _)| text == "Show worktrees in every project")
                .count();
            assert_eq!(
                show_entries,
                if mode.shows_checkouts() { 0 } else { 2 },
                "{case}: {:?}",
                probe.texts
            );
            assert!(
                messages.is_empty(),
                "{case}: hover must not activate rows: {messages:?}"
            );
            let (next, _) = frame(
                &model,
                &state,
                &mut cache,
                &mut renderer,
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: hidden }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                ],
                hidden,
            );
            messages.extend(next);
            assert_eq!(
                messages,
                [SidebarAction::SetWorktreeDisplay {
                    project_id,
                    mode: Some(crate::settings::SidebarWorktrees::Hidden),
                }],
                "{case}: native child click"
            );
        }
    }
}

/// One frame's worth of the real sidebar, laid out the way the runtime
/// lays it out.
fn interface<'a>(
    model: &'a SidebarModel,
    state: &'a SidebarState,
    bounds: Size,
    cache: cosmic::iced::runtime::user_interface::Cache,
    renderer: &mut cosmic::Renderer,
) -> cosmic::iced::runtime::UserInterface<'a, SidebarAction, cosmic::Theme, cosmic::Renderer> {
    cosmic::iced::runtime::UserInterface::build(
        view_in_window(
            model,
            state,
            SidebarMode::Expanded,
            design::NAVIGATION_DEFAULT_WIDTH,
            false,
            &crate::settings::KeyboardShortcuts::default(),
            WindowCorner::default(),
        ),
        bounds,
        cache,
        renderer,
    )
}

/// Drives the real sidebar the way the runtime does, so that a gesture can
/// be judged by the messages it publishes and the frame it paints. A
/// window shorter than the project list is what makes a scroll offset, and
/// the menu geometry that depends on it, observable at all.
struct Sidebar {
    model: SidebarModel,
    state: SidebarState,
    renderer: cosmic::Renderer,
    cache: cosmic::iced::runtime::user_interface::Cache,
    bounds: Size,
}

impl Sidebar {
    /// A window shorter than a row menu, so the menu has to choose its
    /// side and slice itself the way it would on screen.
    fn scrolling() -> Self {
        Self::sized(320.0)
    }

    /// A window with room below the anchor for the whole menu, so its
    /// placement is fixed by the anchor alone. Nothing then moves the menu
    /// if a font or a theme makes it a few pixels taller, which is what
    /// makes measuring it in pixels reliable.
    fn roomy() -> Self {
        Self::sized(640.0)
    }

    /// The same roomy rail, with a channel row above the project's
    /// worktrees.
    fn with_channel(channel: ChannelId) -> Self {
        let mut sidebar = Self::roomy();
        sidebar.model.projects[0].channels.push(SidebarChannel::new(
            channel,
            "Investigate login".into(),
            false,
            None,
            false,
            1,
            true,
            1,
        ));
        sidebar
    }

    fn sized(height: f32) -> Self {
        let mut entry = project();
        entry.worktrees = (2..30)
            .map(|id| worktree(id, &format!("branch-{id}"), false))
            .collect();
        let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
        // Enough editors that the menu is taller than the short window.
        model.external_editors = (0..6)
            .map(|index| SidebarEditor {
                id: format!("editor-{index}"),
                name: format!("Editor {index}"),
                icon: "text-editor-symbolic".to_owned(),
            })
            .collect();
        Self {
            model,
            state: expanded_worktree_state(),
            renderer: headless_renderer(),
            cache: Default::default(),
            bounds: Size::new(design::NAVIGATION_DEFAULT_WIDTH, height),
        }
    }

    fn attention_frame(&mut self) -> (Vec<(String, [f64; 4])>, Vec<u8>) {
        use cosmic::iced::{
            Color,
            advanced::{
                clipboard, mouse,
                renderer::{Headless, Style},
            },
        };
        let mut ui = interface(
            &self.model,
            &self.state,
            self.bounds,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let mut messages = Vec::new();
        ui.update(
            &[],
            mouse::Cursor::Unavailable,
            &mut self.renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(messages.is_empty());
        ui.draw(
            &mut self.renderer,
            &cosmic::Theme::light(),
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let buttons = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| {
                let label = node.node().label()?;
                let bounds = node.node().bounds()?;
                (!node.node().is_hidden() && !node.node().is_disabled()).then(|| {
                    (
                        label.to_owned(),
                        [bounds.x0, bounds.y0, bounds.x1, bounds.y1],
                    )
                })
            })
            .collect();
        self.cache = ui.into_cache();
        let image = self.renderer.screenshot(
            Size::new(self.bounds.width as u32, self.bounds.height as u32),
            1.0,
            Color::BLACK,
        );
        (buttons, image)
    }

    /// The middle of the row or control whose accessible name starts with
    /// `name`.
    fn middle_of(&mut self, name: &str) -> cosmic::iced::Point {
        let (listed, _) = self.attention_frame();
        let Some((_, [left, top, right, bottom])) =
            listed.iter().find(|(label, _)| label.starts_with(name))
        else {
            panic!("{name:?} is not listed: {listed:?}");
        };
        cosmic::iced::Point::new((left + right) as f32 / 2.0, (top + bottom) as f32 / 2.0)
    }

    fn feed(
        &mut self,
        events: &[cosmic::iced::Event],
        cursor: cosmic::iced::Point,
    ) -> Vec<SidebarAction> {
        use cosmic::iced::advanced::{clipboard, mouse};
        let mut messages = Vec::new();
        let mut interface = interface(
            &self.model,
            &self.state,
            self.bounds,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        interface.update(
            events,
            mouse::Cursor::Available(cursor),
            &mut self.renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        self.cache = interface.into_cache();
        messages
    }

    fn scroll(&mut self, pixels: f32, at: cosmic::iced::Point) {
        use cosmic::iced::{Event, advanced::mouse};
        self.feed(
            &[Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Pixels { x: 0.0, y: pixels },
            })],
            at,
        );
    }

    fn click(
        &mut self,
        button: cosmic::iced::advanced::mouse::Button,
        at: cosmic::iced::Point,
    ) -> Vec<SidebarAction> {
        use cosmic::iced::{Event, advanced::mouse};
        self.feed(
            &[
                Event::Mouse(mouse::Event::ButtonPressed(button)),
                Event::Mouse(mouse::Event::ButtonReleased(button)),
            ],
            at,
        )
    }

    fn move_to(&mut self, at: cosmic::iced::Point) {
        use cosmic::iced::{Event, advanced::mouse};
        self.feed(
            &[Event::Mouse(mouse::Event::CursorMoved { position: at })],
            at,
        );
    }

    /// Measure the actual native popup, including its current clipped
    /// slice, instead of assuming an entry sits below the click anchor.
    fn menu_entry(&mut self, label: &str) -> (Rectangle, Rectangle) {
        use cosmic::iced::advanced::widget::Operation;
        struct Entry<'a> {
            label: &'a str,
            pending: Option<Rectangle>,
            containers: Vec<Rectangle>,
            matches: Vec<(Rectangle, Rectangle)>,
        }
        impl Operation for Entry<'_> {
            fn container(&mut self, _: Option<&Id>, bounds: Rectangle) {
                self.pending = Some(bounds);
            }
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                let container = self.pending.take();
                if let Some(bounds) = container {
                    self.containers.push(bounds);
                }
                visit(self);
                if container.is_some() {
                    self.containers.pop();
                }
            }
            fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
                if text == self.label {
                    // The runtime operates overlays separately from the
                    // base tree. Menu::operate's outer container is the
                    // native popup, not the sidebar behind it.
                    let popup = *self.containers.first().expect("native popup container");
                    self.matches.push((bounds, popup));
                }
            }
        }
        let mut entry = Entry {
            label,
            pending: None,
            containers: Vec::new(),
            matches: Vec::new(),
        };
        let mut interface = interface(
            &self.model,
            &self.state,
            self.bounds,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        interface.operate(&self.renderer, &mut entry);
        self.cache = interface.into_cache();
        assert_eq!(
            entry.matches.len(),
            1,
            "one visible native menu entry {label}"
        );
        entry.matches[0]
    }

    /// The window rows an open row menu paints on, measured against the
    /// same frame with the menu closed and the pointer absent from both,
    /// so that neither the list's scroll position nor hover feedback can
    /// be mistaken for the menu.
    fn menu_rows(scroll: f32) -> Vec<(usize, usize)> {
        Self::menu_rows_for(Self::roomy, MENU_ROW, scroll)
    }

    fn menu_rows_for(
        make: impl Fn() -> Self,
        anchor: cosmic::iced::Point,
        scroll: f32,
    ) -> Vec<(usize, usize)> {
        use cosmic::iced::{
            Color,
            advanced::{
                clipboard, mouse,
                renderer::{Headless, Style},
            },
        };
        let frame = |open: bool| {
            let mut sidebar = make();
            sidebar.scroll(scroll, anchor);
            if open {
                sidebar.click(mouse::Button::Right, anchor);
            }
            sidebar.move_to(anchor);
            // The frame that draws has to be the frame that updated: the
            // runtime keeps an overlay's layout from its own update pass.
            let mut interface = interface(
                &sidebar.model,
                &sidebar.state,
                sidebar.bounds,
                std::mem::take(&mut sidebar.cache),
                &mut sidebar.renderer,
            );
            interface.update(
                &[],
                mouse::Cursor::Unavailable,
                &mut sidebar.renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            interface.draw(
                &mut sidebar.renderer,
                &cosmic::Theme::dark(),
                &Style::default(),
                mouse::Cursor::Unavailable,
            );
            let size = Size::new(sidebar.bounds.width as u32, sidebar.bounds.height as u32);
            (sidebar.renderer.screenshot(size, 1.0, Color::BLACK), size)
        };
        let (closed, size) = frame(false);
        let (opened, _) = frame(true);
        let width = 4 * size.width as usize;
        let mut rows: Vec<(usize, usize)> = Vec::new();
        for y in 0..closed.len() / width {
            let row = y * width..(y + 1) * width;
            if closed[row.clone()] == opened[row] {
                continue;
            }
            match rows.last_mut() {
                Some((_, last)) if *last + 1 == y => *last = y,
                _ => rows.push((y, y)),
            }
        }
        rows
    }
}

/// A worktree row under the pointer whether the list is scrolled or not.
/// The short window slices its menu to the available vertical space.
const MENU_ROW: cosmic::iced::Point = cosmic::iced::Point::new(56.0, 180.0);
/// How far the wheel moves the list in the scrolled half of each case.
const MENU_SCROLL: f32 = -80.0;

#[test]
fn a_row_menu_in_a_scrolled_list_runs_the_entry_for_its_row() {
    use cosmic::iced::advanced::mouse;
    let mut outcomes = Vec::new();
    for scroll in [0.0, MENU_SCROLL] {
        let mut sidebar = Sidebar::scrolling();
        sidebar.scroll(scroll, MENU_ROW);
        let activated = sidebar.click(mouse::Button::Left, MENU_ROW);
        let Some(under_pointer) = activated.iter().find_map(|action| match action {
            SidebarAction::ActivateRow(activation) => match activation.row() {
                SelectionRow::Worktree(_, id) => Some(id),
                _ => None,
            },
            _ => None,
        }) else {
            panic!("a worktree row sits under the pointer (scroll={scroll}): {activated:?}");
        };
        sidebar.click(mouse::Button::Right, MENU_ROW);
        sidebar.feed(
            &[cosmic::iced::Event::Window(
                cosmic::iced::window::Event::RedrawRequested(std::time::Instant::now()),
            )],
            MENU_ROW,
        );
        let (entry, popup) = sidebar.menu_entry("New terminal");
        let viewport = Rectangle::with_size(sidebar.bounds);
        assert!(viewport.contains(entry.center()));
        assert_eq!(
            popup.position(),
            cosmic::iced::Point::ORIGIN,
            "this tall, full-width popup clamps to the short window's origin"
        );
        assert!(popup.height > viewport.height);
        assert!(popup.width <= viewport.width);
        let entry_cursor = entry.center();
        sidebar.move_to(entry_cursor);
        let chosen = sidebar.click(mouse::Button::Left, entry_cursor);
        assert_eq!(
            chosen,
            vec![SidebarAction::ProjectCommand {
                project_id: sidebar.model.projects[0].id,
                worktree_id: Some(under_pointer),
                command: ProjectCommand::NewTerminal,
            }],
            "the measured New terminal row must activate only its original worktree"
        );
        let (worktree, command) = match chosen.first() {
            Some(SidebarAction::ProjectCommand {
                worktree_id,
                command,
                ..
            }) => (*worktree_id, command.clone()),
            other => panic!(
                "choosing a menu entry must run a row command, not fall through to the row \
                     underneath (scroll={scroll}): {other:?}"
            ),
        };
        assert_eq!(
            worktree,
            Some(under_pointer),
            "the menu belongs to the row the pointer opened it over (scroll={scroll})"
        );
        outcomes.push((under_pointer, command));
    }
    let [
        (unscrolled_row, unscrolled_entry),
        (scrolled_row, scrolled_entry),
    ] = outcomes.as_slice()
    else {
        unreachable!("one outcome per scroll state");
    };
    assert_ne!(
        unscrolled_row, scrolled_row,
        "the wheel has to move the list, or the scrolled case tests nothing"
    );
    assert_eq!(
        unscrolled_entry, scrolled_entry,
        "the same reach below the anchor has to land on the same entry, so the menu keeps \
             measuring itself against the window rather than against the scrolled-away content"
    );
}

/// A channel is deletable from the row that shows it, like every other
/// navigation row, and the entry that says so has to reach the
/// application rather than fall through to the row underneath.
#[test]
fn a_channel_row_offers_deleting_the_channel_it_shows() {
    use cosmic::iced::{Point, advanced::mouse};
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(20));
    let mut sidebar = Sidebar::with_channel(channel_id);
    // Find the channel row the way the user does, by clicking until the
    // channel opens: its y depends on the rail's own chrome.
    let row = (0..40)
        .map(|step| Point::new(56.0, 8.0 * step as f32))
        .find(|point| {
            sidebar
                .click(mouse::Button::Left, *point)
                .iter()
                .any(|action| {
                    matches!(action, SidebarAction::ActivateRow(activation)
                    if activation.row() == SelectionRow::Channel(channel_id))
                })
        })
        .expect("the rail draws the project's channel row");

    // The third entry's position follows the native menu's measured
    // height, including fonts and theme padding. Use its painted bounds
    // rather than a fixed distance from the right-click anchor.
    let painted = Sidebar::menu_rows_for(|| Sidebar::with_channel(channel_id), row, 0.0);
    let (top, bottom) = painted
        .iter()
        .find(|(from, to)| *from <= row.y as usize && *to > row.y as usize)
        .expect("the channel menu paints over its anchor");
    // Menus include a shadow and theme padding. Probe only the measured
    // band, remounting each time so another command cannot close the menu
    // before the Delete entry is reached. Assert the entire event result
    // so a menu command cannot hide click-through to the row underneath.
    let attempted: Vec<_> = (*top..=*bottom)
        .step_by(4)
        .map(|y| {
            let mut candidate = Sidebar::with_channel(channel_id);
            candidate.click(mouse::Button::Right, row);
            // The redraw requested by opening a native menu initializes
            // its geometry at the anchor before the pointer leaves it.
            // Feed that frame just as the application event loop does.
            candidate.feed(
                &[cosmic::iced::Event::Window(
                    cosmic::iced::window::Event::RedrawRequested(std::time::Instant::now()),
                )],
                row,
            );
            let entry = Point::new(row.x + 30.0, y as f32);
            candidate.move_to(entry);
            candidate.click(mouse::Button::Left, entry)
        })
        .collect();
    let selected = attempted
        .iter()
        .find(|actions| actions.contains(&SidebarAction::DeleteChannel { channel_id }));
    assert_eq!(
        selected,
        Some(&vec![SidebarAction::DeleteChannel { channel_id }]),
        "Delete must target the channel without opening a row underneath: {attempted:?}",
    );
}

fn left_button(pressed: bool) -> cosmic::iced::Event {
    use cosmic::iced::{Event, advanced::mouse};
    Event::Mouse(if pressed {
        mouse::Event::ButtonPressed(mouse::Button::Left)
    } else {
        mouse::Event::ButtonReleased(mouse::Button::Left)
    })
}

/// The rows `actions` open, which may ask for nothing else.
fn opened(actions: Vec<SidebarAction>) -> Vec<SelectionRow> {
    actions
        .into_iter()
        .map(|action| match action {
            SidebarAction::ActivateRow(activation) => activation.row(),
            other => panic!("not an opened row: {other:?}"),
        })
        .collect()
}

/// A channel's or a pane's row, wherever the list draws it, opens as the button
/// goes down on it. Letting go says nothing more, on the row or away from it.
#[test]
fn a_channel_or_a_pane_opens_as_its_row_is_pressed() {
    use crate::agent::{Activity, ActivityState, Provider};
    let channel = ChannelId::from_uuid(Uuid::from_u128(80));
    let working = CardId::from_uuid(Uuid::from_u128(81));
    let waiting = CardId::from_uuid(Uuid::from_u128(82));
    let mut projects = Sidebar::with_channel(channel);

    // Its Working section stands for channels and panes with rows of its own.
    let mut attention = Sidebar::roomy();
    let mut entry = project();
    entry.channels.push(
        SidebarChannel::new(
            channel,
            "Investigate".into(),
            false,
            Some(ActivityState::Working),
            false,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(
            Some(ActivityState::Working),
            false,
            None,
        )),
    );
    let main = entry.worktrees[0].clone();
    *attention.model.projects = vec![entry];
    let durable = pane_workspace(&[(working, &main.path), (waiting, &main.path)]);
    attention
        .state
        .apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for (card, state) in [
        (working, ActivityState::Working),
        (waiting, ActivityState::Waiting),
    ] {
        attention.state.set_agent_activity(
            card,
            project_id(1),
            main.id,
            Activity::new(Provider::Codex, state),
        );
    }
    refresh_attention(&mut attention.state, &mut attention.model, &durable);

    let channel = SelectionRow::Channel(channel);
    let expect = |sidebar: &mut Sidebar, name: &str, row: SelectionRow| {
        let at = sidebar.middle_of(name);
        for let_go in [at, cosmic::iced::Point::new(at.x, -40.0)] {
            assert_eq!(
                opened(sidebar.feed(&[left_button(true)], at)),
                [row],
                "{name}"
            );
            assert_eq!(sidebar.feed(&[left_button(false)], let_go), [], "{name}");
        }
    };
    expect(&mut projects, "Open channel Investigate login", channel);
    for (name, row) in [
        ("Open pane Agent in main, ", SelectionRow::Card(waiting)),
        ("Open channel Investigate in Cagents, ", channel),
        (
            "Open pane Agent in Cagents › main, ",
            SelectionRow::Card(working),
        ),
    ] {
        expect(&mut attention, name, row);
    }
}

/// Opening a worktree for the first time makes a channel, which stays, and a
/// project's heading folds what a drag may be about to pick up, so both wait
/// until the button is let go and can be let off by moving away.
#[test]
fn a_worktree_or_a_project_waits_for_the_release() {
    let mut sidebar = Sidebar::roomy();
    let project = sidebar.model.projects[0].id;
    let worktree = sidebar.model.projects[0].worktrees[0].id;
    for (name, row) in [
        (
            "Open worktree branch-2, ",
            SelectionRow::Worktree(project, worktree),
        ),
        ("Project Cagents", SelectionRow::Project(project)),
    ] {
        let at = sidebar.middle_of(name);
        assert_eq!(sidebar.feed(&[left_button(true)], at), [], "{name}");
        let away = cosmic::iced::Point::new(at.x, -40.0);
        assert_eq!(sidebar.feed(&[left_button(false)], away), [], "{name}");
        assert_eq!(sidebar.feed(&[left_button(true)], at), [], "{name}");
        assert_eq!(
            opened(sidebar.feed(&[left_button(false)], at)),
            [row],
            "{name}"
        );
    }
}

/// With Ctrl or Shift held, a press selects the row and opens nothing.
#[test]
fn a_press_that_selects_a_row_does_not_open_it() {
    use cosmic::iced::{Event, keyboard};
    let channel = ChannelId::from_uuid(Uuid::from_u128(80));
    let mut sidebar = Sidebar::with_channel(channel);
    let at = sidebar.middle_of("Open channel Investigate login");
    for (modifiers, intent) in [
        (keyboard::Modifiers::COMMAND, SelectionIntent::Toggle),
        (
            keyboard::Modifiers::SHIFT,
            SelectionIntent::Range { extend: false },
        ),
    ] {
        let held = Event::Keyboard(keyboard::Event::ModifiersChanged(modifiers));
        let row = SelectionRow::Channel(channel);
        assert_eq!(
            sidebar.feed(&[held, left_button(true)], at),
            [SidebarAction::SelectRows { row, intent }]
        );
        assert_eq!(sidebar.feed(&[left_button(false)], at), []);
    }
}

/// A channel opens as it is picked up, as a tab does in a browser, and is then
/// moved. Nothing opens where it is dropped.
#[test]
fn a_dragged_channel_opens_and_moves() {
    use cosmic::iced::{Event, Vector, advanced::mouse};
    let [first, second] = [90, 91].map(|id| ChannelId::from_uuid(Uuid::from_u128(id)));
    let mut sidebar = Sidebar::with_channel(first);
    sidebar.model.projects[0].channels.push(SidebarChannel::new(
        second,
        "Review login".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    ));
    let from = sidebar.middle_of("Open channel Investigate login");
    let to = sidebar.middle_of("Open channel Review login") + Vector::new(0.0, 8.0);
    assert_eq!(
        opened(sidebar.feed(&[left_button(true)], from)),
        [SelectionRow::Channel(first)]
    );
    let moved = Event::Mouse(mouse::Event::CursorMoved { position: to });
    assert_eq!(sidebar.feed(&[moved], to), [SidebarAction::ListHover(true)]);
    let dropped = sidebar.feed(&[left_button(false)], to);
    assert!(
        matches!(
            dropped.as_slice(),
            [SidebarAction::ReorderMember { source, before, .. }]
                if *source == SelectionRow::Channel(first)
                    && *before != Some(SelectionRow::Channel(second))
        ),
        "{dropped:?}"
    );
}

/// A finger that goes down on a row may be about to scroll the list, so it opens
/// the row as it lifts.
#[test]
fn a_finger_opens_a_channel_as_it_lifts() {
    use cosmic::iced::{Event, touch};
    let channel = ChannelId::from_uuid(Uuid::from_u128(92));
    let mut sidebar = Sidebar::with_channel(channel);
    let position = sidebar.middle_of("Open channel Investigate login");
    let id = touch::Finger(1);
    assert_eq!(
        sidebar.feed(
            &[Event::Touch(touch::Event::FingerPressed { id, position })],
            position
        ),
        []
    );
    assert_eq!(
        opened(sidebar.feed(
            &[Event::Touch(touch::Event::FingerLifted { id, position })],
            position
        )),
        [SelectionRow::Channel(channel)]
    );
}

#[test]
fn a_row_menu_paints_where_it_answers_the_pointer() {
    // The band a menu paints on starts at the pointer and runs down the
    // window. Opening it also repaints the row it was opened on, which
    // borders that band from above, so the two cases are compared by how
    // far the menu reaches rather than by where the repainting starts.
    let band = |painted: Vec<(usize, usize)>, list: &str| {
        painted
            .iter()
            .copied()
            .find(|(from, to)| *from <= MENU_ROW.y as usize && *to > MENU_ROW.y as usize)
            .unwrap_or_else(|| {
                panic!("{list} row's menu paints where the pointer opened it: {painted:?}")
            })
    };
    let (_, unscrolled) = band(Sidebar::menu_rows(0.0), "an unscrolled");
    let (_, scrolled) = band(Sidebar::menu_rows(MENU_SCROLL), "a scrolled");
    assert_eq!(
        scrolled, unscrolled,
        "a scrolled row's menu has to reach as far down the window as an unscrolled one, or \
             it is drawn somewhere other than where it takes clicks"
    );
}

#[test]
fn clicking_beside_an_open_row_menu_only_dismisses_it() {
    use cosmic::iced::{Point, advanced::mouse};
    // Leave genuine space outside the popup. In a window shorter than
    // this tall menu, clamping deliberately covers this header point.
    let beside = Point::new(24.0, 20.0);
    for scroll in [0.0, MENU_SCROLL] {
        let mut closed = Sidebar::roomy();
        closed.scroll(scroll, MENU_ROW);
        let header_action = closed.click(mouse::Button::Left, beside);
        assert!(!header_action.is_empty(), "the underlying header is active");
        let mut sidebar = Sidebar::roomy();
        sidebar.scroll(scroll, MENU_ROW);
        sidebar.click(mouse::Button::Right, MENU_ROW);
        sidebar.move_to(MENU_ROW);
        let (_, popup) = sidebar.menu_entry("New terminal");
        assert!(
            !popup.contains(beside),
            "the dismissal point must be outside the actual native popup: {popup:?}"
        );
        let dismissing = sidebar.click(mouse::Button::Left, beside);
        assert_eq!(
            dismissing,
            Vec::new(),
            "a click beside an open menu dismisses it rather than reaching the control it \
                 covers (scroll={scroll})"
        );
        let reachable = sidebar.click(mouse::Button::Left, beside);
        assert_eq!(
            reachable, header_action,
            "the dismissed menu leaves that control usable again (scroll={scroll})"
        );
    }
}

#[test]
fn full_sidebar_hover_reveals_project_commands_without_moving_disclosure() {
    use cosmic::iced::{
        Point, Rectangle,
        advanced::{
            mouse,
            widget::{Operation, operation},
        },
    };

    struct ControlBounds {
        target: Id,
        bounds: Option<Rectangle>,
    }
    impl Operation for ControlBounds {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.target) {
                self.bounds = Some(bounds);
            }
        }
    }

    let control_bounds = |sidebar: &mut Sidebar, target: Id| {
        let mut bounds = ControlBounds {
            target,
            bounds: None,
        };
        let mut interface = interface(
            &sidebar.model,
            &sidebar.state,
            sidebar.bounds,
            std::mem::take(&mut sidebar.cache),
            &mut sidebar.renderer,
        );
        interface.operate(&sidebar.renderer, &mut bounds);
        sidebar.cache = interface.into_cache();
        bounds.bounds.expect("the project control is mounted")
    };

    for expanded in [true, false] {
        let mut sidebar = Sidebar::roomy();
        let project = sidebar.model.projects[0].id;
        let chrome = sidebar.model.projects[0].chrome.clone();
        if !expanded {
            sidebar.state.apply(&SidebarAction::ToggleProject(project));
        }
        sidebar.move_to(Point::new(400.0, 400.0));
        let resting_identity = control_bounds(&mut sidebar, chrome.open_id.clone());
        let resting_disclosure = control_bounds(&mut sidebar, chrome.toggle_id.clone());

        sidebar.move_to(resting_identity.center());
        let hovered_identity = control_bounds(&mut sidebar, chrome.open_id.clone());
        let hovered_disclosure = control_bounds(&mut sidebar, chrome.toggle_id.clone());
        assert_eq!(
            hovered_identity.width,
            resting_identity.width - 2.0 * ICON_CONTROL_SIZE,
            "pointer movement alone reveals creation commands (expanded={expanded})",
        );
        assert_eq!(
            hovered_disclosure, resting_disclosure,
            "hover cannot move the disclosure target (expanded={expanded})",
        );

        let channel = control_bounds(&mut sidebar, chrome.new_channel_id.clone());
        let actions = sidebar.click(mouse::Button::Left, channel.center());
        assert!(
            actions.contains(&SidebarAction::NewChannel {
                project_id: project
            }),
            "the revealed command responds without opening the project: {actions:?}",
        );
        assert!(!actions.iter().any(
            |action| matches!(action, SidebarAction::ActivateRow(activation)
            if activation.row() == SelectionRow::Project(project))
        ));
    }
}

#[test]
fn project_drag_does_not_activate_the_pressed_header() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let content = widget::column::with_children((1..=2).map(|id| {
        button::custom(design::body("Project"))
            .height(PROJECT_HEADER_HEIGHT)
            .width(240)
            .on_press(SidebarAction::ToggleProject(project_id(id)))
            .into()
    }));
    let mut element = RowInteraction::projects(
        content.into(),
        vec![Some(project_id(1)), Some(project_id(2))],
        true,
        row_interaction::StickyViewport::default(),
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(240.0, 2.0 * PROJECT_HEADER_HEIGHT));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let origin = Point::new(100.0, PROJECT_HEADER_HEIGHT / 2.0);
    let end = Point::new(100.0, 1.9 * PROJECT_HEADER_HEIGHT);
    assert_eq!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&node),
            mouse::Cursor::Available(origin),
            &viewport,
            &renderer,
        ),
        mouse::Interaction::Grab,
        "project titles expose their existing drag gesture",
    );
    let mut dispatch = |event: Event, point: Point| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    };
    // A scrollable translates the cursor but not CursorMoved's raw position.
    // Jitter below the threshold must remain a click even after scrolling.
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    let jitter = Point::new(origin.x + 3.0, origin.y);
    let raw_jitter = Point::new(jitter.x, jitter.y - 100.0);
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved {
                position: raw_jitter
            }),
            jitter
        )
        .is_empty()
    );
    assert_eq!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            jitter
        ),
        vec![SidebarAction::ToggleProject(project_id(1))],
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    let raw_end = Point::new(end.x, end.y - 100.0);
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved { position: raw_end }),
            end
        )
        .is_empty()
    );
    assert_eq!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            end
        ),
        vec![SidebarAction::ReorderProject {
            project: project_id(1),
            before: None
        }],
    );
    // A release outside the pane cancels instead of using a stale target.
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved { position: end }),
            end
        )
        .is_empty()
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Point::new(-10.0, end.y),
        )
        .is_empty()
    );
}

#[test]
fn new_channels_precede_saved_mixed_navigation_without_reordering_existing_destinations() {
    use crate::workspace_model::NavigationItem;
    let mut entry = project();
    entry.worktrees = vec![worktree(20, "main", false), worktree(21, "feature", false)].into();
    let old = ChannelId::new();
    let ids: Vec<_> = (0..6).map(|_| ChannelId::new()).collect();
    for (index, id) in std::iter::once(&old).chain(&ids).enumerate() {
        entry.channels.push(SidebarChannel::new(
            *id,
            format!("Conversation {index}"),
            false,
            None,
            false,
            0,
            false,
            index as u32,
        ));
    }
    entry.navigation_order = vec![
        NavigationItem::Worktree(entry.worktrees[1].path.clone()),
        NavigationItem::Channel(old),
        NavigationItem::Worktree(entry.worktrees[0].path.clone()),
    ];
    let owner = entry.id;
    let worktrees = [entry.worktrees[1].id, entry.worktrees[0].id];
    let mut other = project();
    other.id = project_id(99);
    let unrelated = other.clone();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry, other]);
    let mut state = expanded_worktree_state();
    let mut expected = vec![SelectionRow::Project(owner)];
    expected.extend(ids.iter().rev().copied().map(SelectionRow::Channel));
    expected.extend([
        SelectionRow::Worktree(owner, worktrees[0]),
        SelectionRow::Channel(old),
        SelectionRow::Worktree(owner, worktrees[1]),
    ]);
    let visible = visible_selection_rows(&model, &state, false);
    assert_eq!(&visible[..expected.len()], expected.as_slice());
    let cycle = workspace_cycle(&model, &state);
    assert_eq!(
        cycle[..6]
            .iter()
            .map(|action| match action {
                SidebarAction::OpenChannel { channel_id } => *channel_id,
                _ => panic!("a new channel must precede every saved worktree"),
            })
            .collect::<Vec<_>>(),
        ids.iter().rev().copied().collect::<Vec<_>>()
    );
    assert_eq!(model.projects[1], unrelated);
    let mut active = model.clone();
    active.projects[0].channels[0].activity = Some(crate::agent::ActivityState::Working);
    active.projects[0].channels[0].unread = true;
    assert_eq!(
        visible_selection_rows(&active, &state, false),
        visible,
        "activity and unread state do not change creation or manual order"
    );
    // An intentional later drag can place the new destination anywhere.
    let mut arranged = model.clone();
    arranged.projects[0]
        .navigation_order
        .push(NavigationItem::Channel(ids[5]));
    let rows = visible_selection_rows(&arranged, &state, false);
    assert_eq!(rows[1], SelectionRow::Channel(ids[4]));
    assert_eq!(rows[expected.len() - 1], SelectionRow::Channel(ids[5]));
    state.nav.query = "feature".into();
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(owner),
            SelectionRow::Worktree(owner, worktrees[0])
        ],
        "search relevance remains independent of manual and creation ordering"
    );
}

#[test]
fn revealing_a_new_channel_scrolls_the_real_sidebar_without_taking_composer_focus() {
    use cosmic::iced::runtime::{Action, UserInterface, user_interface::Cache};
    use cosmic::iced::{
        Rectangle, Vector,
        advanced::widget::{Operation, operation},
        futures::StreamExt,
    };
    #[derive(Default)]
    struct Probe {
        offset: Option<f32>,
        viewport: Option<Rectangle>,
        focused: Option<Id>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.focused = id.cloned();
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&stable_id("projects.scroll")) {
                self.offset = Some(translation.y);
                self.viewport = Some(bounds);
            }
        }
    }
    let mut first = project();
    first.worktrees = (20..60)
        .map(|id| worktree(id, &format!("branch-{id}"), false))
        .collect();
    let mut last = project();
    last.id = project_id(99);
    last.name = "Last project".into();
    last.worktrees.clear();
    last.channels.clear();
    let channel = ChannelId::new();
    last.channels.push(SidebarChannel::new(
        channel,
        "Newest conversation".into(),
        true,
        None,
        false,
        0,
        true,
        1,
    ));
    let label = last.channels[0].accessible_name.clone();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![first, last]);
    let state = expanded_worktree_state();
    let foreign = Id::new("new-channel-test-composer");
    let content = widget::column::with_children(vec![
        widget::container(project_list(&model, &state, false, false))
            .height(180)
            .into(),
        widget::text_input("Draft", "Keep editing here")
            .id(foreign.clone())
            .on_input(SidebarAction::SearchChanged)
            .into(),
    ]);
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        content,
        Size::new(280.0, 240.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::focusable::focus::<()>(foreign.clone()),
    );
    let mut before = Probe::default();
    ui.operate(&renderer, &mut before);
    assert_eq!(before.offset, Some(0.0));
    assert_eq!(before.focused, Some(foreign.clone()));
    let target = selection_row_focus_id(SelectionRow::Channel(channel));
    let mut stream =
        cosmic::iced::runtime::task::into_stream(reveal::<()>(target.clone())).unwrap();
    cosmic::iced::futures::executor::block_on(async {
        while let Some(action) = stream.next().await {
            let Action::Widget(mut operation) = action else {
                panic!("reveal is a native widget operation only")
            };
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    operation::Outcome::None => break,
                    _ => panic!("reveal must not emit an app or provider action"),
                }
            }
        }
    });
    let mut after = Probe::default();
    ui.operate(&renderer, &mut after);
    assert!(
        after.offset.unwrap() > 0.0,
        "the real project scrollable moved"
    );
    assert_eq!(after.focused, Some(foreign));
    let nodes = ui.a11y_nodes(cosmic::iced::mouse::Cursor::Unavailable);
    let bounds = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .find(|node| {
            node.node().role() == iced_accessibility::accesskit::Role::Button
                && node.node().label() == Some(label.as_ref())
        })
        .expect("the actual channel button remains accessible")
        .node()
        .bounds()
        .unwrap();
    let viewport = after.viewport.unwrap();
    assert!(
        bounds.y0 >= f64::from(viewport.y) - 0.01
            && bounds.y1 <= f64::from(viewport.y + viewport.height) + 0.01
    );
    assert!(bounds.x1 > bounds.x0 && bounds.y1 > bounds.y0);
    // A subsequent explicit keyboard-navigation command still takes focus.
    let mut stream =
        cosmic::iced::runtime::task::into_stream(focus_and_reveal::<()>(target.clone())).unwrap();
    cosmic::iced::futures::executor::block_on(async {
        while let Some(Action::Widget(mut operation)) = stream.next().await {
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    });
    let mut focused = Probe::default();
    ui.operate(&renderer, &mut focused);
    assert_eq!(focused.focused, Some(target));
}

#[test]
fn a_revealed_row_clears_the_fades_at_either_edge() {
    let fade = crate::interaction::OVERFLOW_FADE;
    // A 32 px row in a 180 px viewport over 1000 px of list, at 400.
    // Already clear of both fades: it stays put.
    assert_eq!(reveal_scroll(60.0..92.0, 0.0, 180.0, 1000.0, 400.0), 400.0);
    // Under the bottom fade: it ends a fade's depth above the edge.
    assert_eq!(
        reveal_scroll(140.0..172.0, 0.0, 180.0, 1000.0, 400.0),
        400.0 + 172.0 + fade - 180.0
    );
    // Under the top edge, or the fade below a pinned 32 px header: it
    // starts a fade's depth below either.
    assert_eq!(
        reveal_scroll(10.0..42.0, 0.0, 180.0, 1000.0, 400.0),
        400.0 + 10.0 - fade
    );
    assert_eq!(
        reveal_scroll(40.0..72.0, 32.0, 180.0, 1000.0, 400.0),
        400.0 + 40.0 - fade - 32.0
    );
    // At the list's ends nothing lies beyond and nothing fades: the
    // first and last rows may sit flush.
    assert_eq!(reveal_scroll(-4.0..28.0, 0.0, 180.0, 1000.0, 4.0), 0.0);
    assert_eq!(
        reveal_scroll(160.0..192.0, 0.0, 180.0, 1000.0, 812.0),
        820.0
    );
    // A viewport too short for both margins shares what room it has,
    // and a second reveal settles where the first left the row.
    let first = reveal_scroll(100.0..132.0, 0.0, 40.0, 1000.0, 400.0);
    assert_eq!(first, 400.0 + 100.0 - 4.0);
    assert_eq!(reveal_scroll(4.0..36.0, 0.0, 40.0, 1000.0, first), first);
}

/// The list's top fade stops short of the nearest project header and
/// gives way to a pinned one, so it never switches at full depth: as the
/// gap between two projects crosses the edge it grows and recedes with
/// the scroll, a pixel at a time.
#[test]
fn the_top_fade_grows_with_the_distance_to_the_nearest_header() {
    use cosmic::iced::advanced::{clipboard, widget::operation};
    use cosmic::iced::mouse;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    let projects = (0..3)
        .map(|index| {
            let mut project = project();
            project.id = project_id(90 + index);
            project.name = format!("Project {index}");
            project.worktrees.clear();
            project.pull_requests.clear();
            project.channels = (0..4)
                .map(|channel| {
                    SidebarChannel::new(
                        ChannelId::new(),
                        format!("Conversation {index}.{channel}"),
                        true,
                        None,
                        false,
                        0,
                        true,
                        1,
                    )
                })
                .collect();
            project
        })
        .collect();
    let model = SidebarModel::ready(SidebarMode::Expanded, projects);
    let state = expanded_worktree_state();
    let mut renderer = headless_renderer();
    // The compact rail wraps each project in a container of its own.
    for compact in [false, true] {
        let mut depths = Vec::new();
        for offset in (0..=450).map(|step| step as f32) {
            let mut ui = UserInterface::build(
                widget::container(project_list(&model, &state, compact, false)).height(180),
                Size::new(280.0, 180.0),
                Cache::new(),
                &mut renderer,
            );
            ui.operate(
                &renderer,
                &mut operation::scrollable::scroll_to::<()>(
                    stable_id("projects.scroll"),
                    operation::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(offset),
                    },
                ),
            );
            // An event lets the fade read the scroll it now has.
            ui.update(
                &[cosmic::iced::Event::Mouse(mouse::Event::CursorLeft)],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            let drawn = crate::interaction::capture_top_fades(|| {
                ui.draw(
                    &mut renderer,
                    &cosmic::Theme::dark(),
                    &cosmic::iced::advanced::renderer::Style::default(),
                    mouse::Cursor::Unavailable,
                );
            });
            assert_eq!(drawn.len(), 1, "one list, one fade");
            depths.push((offset, drawn[0]));
        }
        for pair in depths.windows(2) {
            let ((_, before), (offset, after)) = (pair[0], pair[1]);
            assert!(
                (after - before).abs() <= 1.0 + 0.01,
                "the top fade jumped from {before} to {after} at {offset} (compact: {compact})"
            );
        }
        assert!(
            depths.iter().any(|(_, depth)| *depth == 0.0),
            "a pinned header holds the edge (compact: {compact})"
        );
        // Well past the start of the list, where the fade could otherwise
        // be at its full depth, it stops short as a gap between projects
        // crosses the edge.
        assert!(
            depths.iter().any(
                |(offset, depth)| *offset > crate::interaction::OVERFLOW_FADE
                    && *depth > 0.0
                    && *depth < crate::interaction::OVERFLOW_FADE
            ),
            "the fade stops short of a header between projects (compact: {compact}): {depths:?}"
        );
    }
}

#[test]
fn upward_reveal_keeps_the_channel_below_its_own_sticky_header_and_preserves_focus() {
    use cosmic::iced::runtime::{Action, UserInterface, user_interface::Cache};
    use cosmic::iced::{
        Rectangle, Vector,
        advanced::widget::{Operation, operation},
        futures::StreamExt,
    };
    #[derive(Default)]
    struct Probe {
        offset: f32,
        viewport: Rectangle,
        focused: Option<Id>,
        bounds: std::collections::HashMap<Id, Rectangle>,
        member_insets: Vec<f32>,
        row_insets: std::collections::HashMap<Id, f32>,
    }
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if let Some(id) = id {
                self.bounds.insert(id.clone(), bounds);
                self.row_insets.insert(
                    id.clone(),
                    self.member_insets.last().copied().unwrap_or_default(),
                );
            }
            if state.is_focused() {
                self.focused = id.cloned();
            }
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            match state.downcast_ref::<row_interaction::RevealInset>() {
                Some(row_interaction::RevealInset::Enter(height)) => {
                    self.member_insets.push(*height)
                }
                Some(row_interaction::RevealInset::Pinned) => self.member_insets.push(0.0),
                Some(row_interaction::RevealInset::Exit) => {
                    self.member_insets.pop();
                }
                None => {}
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&stable_id("projects.scroll")) {
                self.offset = translation.y;
                self.viewport = bounds;
            }
        }
    }
    let mut project = project();
    let owner = project.id;
    let header_label = project.chrome.heading_name.clone();
    project.worktrees = (20..60)
        .map(|id| worktree(id, &format!("branch-{id}"), false))
        .collect();
    project.pull_requests.clear();
    let channel = ChannelId::new();
    project.channels.push(SidebarChannel::new(
        channel,
        "Newest conversation".into(),
        true,
        None,
        false,
        0,
        true,
        1,
    ));
    let label = project.channels[0].accessible_name.clone();
    let preceding = SidebarProject::new(
        project_id(98),
        RepositoryId::new(),
        "Preceding project".into(),
        "/preceding/.git".into(),
        Vec::new(),
        Vec::new(),
    );
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![preceding, project]);
    let state = expanded_worktree_state();
    let composer = Id::new("upward-reveal-composer");
    let content = widget::column::with_children(vec![
        widget::Space::new().height(37).into(),
        widget::container(project_list(&model, &state, false, false))
            .height(180)
            .into(),
        widget::text_input("Draft", "Keep editing here")
            .id(composer.clone())
            .on_input(SidebarAction::SearchChanged)
            .into(),
    ]);
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        content,
        Size::new(280.0, 280.0),
        Cache::new(),
        &mut renderer,
    );
    let target = selection_row_focus_id(SelectionRow::Channel(channel));
    for focus in [false, true] {
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                stable_id("projects.scroll"),
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(640.0),
                },
            ),
        );
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(composer.clone()),
        );
        let mut before = Probe::default();
        ui.operate(&renderer, &mut before);
        assert!(before.offset > 0.0);
        assert!(
            before.viewport.y > 0.0,
            "the real scroll viewport is translated below other UI"
        );
        let task = if focus {
            focus_and_reveal::<()>(target.clone())
        } else {
            reveal::<()>(target.clone())
        };
        let mut stream = cosmic::iced::runtime::task::into_stream(task).unwrap();
        cosmic::iced::futures::executor::block_on(async {
            while let Some(action) = stream.next().await {
                let Action::Widget(mut operation) = action else {
                    panic!("widget operation only")
                };
                loop {
                    ui.operate(&renderer, operation.as_mut());
                    match operation.finish() {
                        operation::Outcome::Chain(next) => operation = next,
                        operation::Outcome::None => break,
                        _ => panic!("no app or provider effect"),
                    }
                }
            }
        });
        let mut after = Probe::default();
        ui.operate(&renderer, &mut after);
        assert!(after.offset < before.offset);
        assert_eq!(
            after.focused,
            Some(if focus {
                target.clone()
            } else {
                composer.clone()
            })
        );
        let nodes = ui.a11y_nodes(cosmic::iced::mouse::Cursor::Unavailable);
        let bounds = |label: &str| {
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find(|node| {
                    node.node().role() == iced_accessibility::accesskit::Role::Button
                        && node.node().label() == Some(label)
                })
                .unwrap()
                .node()
                .bounds()
                .unwrap()
        };
        let header = bounds(header_label.as_ref());
        let row = bounds(label.as_ref());
        assert!(header.y1 > header.y0);
        assert!(
            row.y0 >= header.y1 - 0.01,
            "the sticky header must not cover the revealed channel: {header:?} {row:?}; raw row={:?}, raw header={:?}, inset={:?}, offset={}, viewport={:?}, focus={focus}",
            after.bounds.get(&target),
            after
                .bounds
                .get(&selection_row_focus_id(SelectionRow::Project(owner))),
            after.row_insets.get(&target),
            after.offset,
            after.viewport
        );
        assert!(row.y1 <= f64::from(after.viewport.y + after.viewport.height) + 0.01);
        let raw_row = after.bounds[&target];
        let raw_header = after.bounds[&selection_row_focus_id(SelectionRow::Project(owner))];
        assert!((row.y0 - f64::from(raw_row.y - after.offset)).abs() < 0.01);
        assert!((header.y0 - f64::from(raw_header.y - after.offset)).abs() < 0.01);
        // The channel leads its group, so revealing it clear of the top
        // edge's fade brings its header down off that edge with it.
        assert!(
            (header.y0 - f64::from(after.viewport.y + crate::interaction::OVERFLOW_FADE)).abs()
                < 0.01
        );
        assert_eq!(after.row_insets[&target], raw_header.height);
        // Accessibility and operation were checked before any paint. Now
        // observe the real Group header draw, independent of either report.
        let painted = row_interaction::capture_headers(row_interaction::HeaderPass::Draw, || {
            ui.draw(
                &mut renderer,
                &cosmic::Theme::default(),
                &cosmic::iced::advanced::renderer::Style::default(),
                cosmic::iced::mouse::Cursor::Unavailable,
            );
        });
        assert!(
            painted
                .iter()
                .any(|paint| (f64::from(paint.y) - header.y0).abs() < 0.01
                    && (f64::from(paint.height) - (header.y1 - header.y0)).abs() < 0.01),
            "actual painted header must match accessibility: {painted:?} {header:?}"
        );
        // The header's layer reaches past it as far as a focused row's
        // ring does: a clip at the header's own bounds cut the ring's top
        // and bottom edges.
        let clips = row_interaction::capture_headers(row_interaction::HeaderPass::Clip, || {
            ui.draw(
                &mut renderer,
                &cosmic::Theme::default(),
                &cosmic::iced::advanced::renderer::Style::default(),
                cosmic::iced::mouse::Cursor::Unavailable,
            );
        });
        let reach = f64::from(crate::ui_controls::FOCUS_RING_REACH);
        assert!(
            clips.iter().any(|clip| {
                f64::from(clip.y) <= header.y0 - reach + 0.01
                    && f64::from(clip.y + clip.height) >= header.y1 + reach - 0.01
            }),
            "the header's layer holds a focused row's whole ring: {clips:?} {header:?}"
        );
        assert_eq!(
            ui.dnd_rectangles(0, &renderer).as_ref().len(),
            1,
            "only the composer takes drops; the list has no target"
        );
        if !focus {
            ui = ui.relayout(Size::new(240.0, 280.0), &mut renderer);
        }
    }
    // Project headers themselves need no member inset and keep their
    // displayed sticky position when explicitly focused.
    let header_target = selection_row_focus_id(SelectionRow::Project(owner));
    let mut header_before = Probe::default();
    ui.operate(&renderer, &mut header_before);
    let mut stream =
        cosmic::iced::runtime::task::into_stream(focus_and_reveal::<()>(header_target.clone()))
            .unwrap();
    cosmic::iced::futures::executor::block_on(async {
        while let Some(Action::Widget(mut operation)) = stream.next().await {
            loop {
                ui.operate(&renderer, operation.as_mut());
                match operation.finish() {
                    operation::Outcome::Chain(next) => operation = next,
                    _ => break,
                }
            }
        }
    });
    let mut focused = Probe::default();
    ui.operate(&renderer, &mut focused);
    assert_eq!(focused.focused, Some(header_target));
    assert_eq!(
        focused.offset, header_before.offset,
        "an already visible sticky header must not scroll by a member inset"
    );
}

#[test]
fn manual_navigation_interleaves_channels_and_worktrees_for_keyboard_navigation() {
    use crate::workspace_model::NavigationItem;
    let mut entry = project();
    entry.worktrees = vec![worktree(20, "main", false), worktree(21, "feature", false)].into();
    let channel = ChannelId::new();
    entry.channels.push(SidebarChannel::new(
        channel,
        "Discussion".into(),
        false,
        None,
        false,
        0,
        false,
        1,
    ));
    entry.navigation_order = vec![
        NavigationItem::Worktree(entry.worktrees[1].path.clone()),
        NavigationItem::Channel(channel),
        NavigationItem::Worktree(entry.worktrees[0].path.clone()),
    ];
    let owner = entry.id;
    let first = entry.worktrees[1].id;
    let last = entry.worktrees[0].id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let state = expanded_worktree_state();
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(owner),
            SelectionRow::Worktree(owner, first),
            SelectionRow::Channel(channel),
            SelectionRow::Worktree(owner, last)
        ]
    );
    let cycle = workspace_cycle(&model, &state);
    assert!(
        matches!(&cycle[0], SidebarAction::OpenWorktree { worktree_id, .. } if *worktree_id == first)
    );
    assert!(
        matches!(&cycle[1], SidebarAction::OpenChannel { channel_id } if *channel_id == channel)
    );
    assert!(
        matches!(&cycle[2], SidebarAction::OpenWorktree { worktree_id, .. } if *worktree_id == last)
    );
    // Search keeps its existing relevance order instead of a manual override.
    let mut search = state;
    search.nav.query = "feature".into();
    assert_eq!(
        visible_selection_rows(&model, &search, false),
        vec![
            SelectionRow::Project(owner),
            SelectionRow::Worktree(owner, first)
        ]
    );
}

#[test]
fn nested_member_drag_translates_accessibility_bounds_once_when_scrolled() {
    use cosmic::iced::{Vector, mouse};
    let renderer = headless_renderer();
    let row = SelectionRow::Worktree(project_id(9), WorktreeId::from_uuid(Uuid::from_u128(1)));
    let button = button::custom(design::body("Worktree"))
        .name("Drag accessibility worktree")
        .width(240)
        .height(PROJECT_HEADER_HEIGHT)
        .on_press(SidebarAction::OpenRepositoryPicker);
    let members = RowInteraction::members(
        widget::column::with_children(vec![
            button.into(),
            crate::ui_controls::field::TextInput::new("Rename worktree", "nonce")
                .on_input(|_| SidebarAction::OpenRepositoryPicker)
                .into(),
        ])
        .into(),
        project_id(9),
        vec![row],
        Vec::new(),
        true,
    );
    let mut element = RowInteraction::projects(
        widget::column::with_children(vec![members]).into(),
        vec![Some(project_id(9))],
        true,
        row_interaction::StickyViewport::default(),
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(240.0, 512.0)),
    );
    let bounds = |offset, label| {
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&node).with_virtual_offset(Vector::new(0.0, offset)),
            &tree,
            mouse::Cursor::Unavailable,
        );
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .find(|node| node.node().label() == Some(label))
            .unwrap()
            .node()
            .bounds()
            .unwrap()
    };
    for label in ["Drag accessibility worktree", "Rename worktree"] {
        let normal = bounds(0.0, label);
        let scrolled = bounds(40.0, label);
        assert_eq!(scrolled.y0, normal.y0 - 40.0);
        assert_eq!(scrolled.y1, normal.y1 - 40.0);
        assert_eq!(scrolled.x0, normal.x0);
        assert_eq!(scrolled.x1, normal.x1);
    }
}

#[test]
fn deleting_member_cannot_initiate_a_reorder() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let row = SelectionRow::Worktree(project_id(9), WorktreeId::from_uuid(Uuid::from_u128(1)));
    let content = widget::column::with_children(vec![
        button::custom(design::body("Deleting worktree"))
            .width(240)
            .height(PROJECT_HEADER_HEIGHT)
            .into(),
    ]);
    let mut element =
        RowInteraction::members(content.into(), project_id(9), vec![row], vec![row], true);
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(240.0, PROJECT_HEADER_HEIGHT));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let origin = Point::new(100.0, PROJECT_HEADER_HEIGHT / 2.0);
    let end = Point::new(100.0, PROJECT_HEADER_HEIGHT - 1.0);
    assert_ne!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&node),
            mouse::Cursor::Available(origin),
            &viewport,
            &renderer
        ),
        mouse::Interaction::Grab
    );
    let mut messages = Vec::new();
    for (event, point) in [
        (
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin,
        ),
        (
            Event::Mouse(mouse::Event::CursorMoved { position: end }),
            end,
        ),
        (
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            end,
        ),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert!(messages.is_empty(), "disabled member emitted {messages:?}");
}

#[test]
fn member_drag_does_not_activate_the_pressed_row() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let content = widget::column::with_children((1..=2).map(|id| {
        button::custom(design::body("Project"))
            .height(PROJECT_HEADER_HEIGHT)
            .width(240)
            .on_press(SidebarAction::ToggleProject(project_id(id)))
            .into()
    }));
    let mut element = RowInteraction::members(
        content.into(),
        project_id(9),
        vec![
            SelectionRow::Worktree(project_id(9), WorktreeId::from_uuid(Uuid::from_u128(1))),
            SelectionRow::Channel(ChannelId::new()),
        ],
        Vec::new(),
        true,
    );
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(240.0, 2.0 * PROJECT_HEADER_HEIGHT));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let origin = Point::new(100.0, PROJECT_HEADER_HEIGHT / 2.0);
    let end = Point::new(100.0, 1.9 * PROJECT_HEADER_HEIGHT);
    assert_eq!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&node),
            mouse::Cursor::Available(origin),
            &viewport,
            &renderer,
        ),
        mouse::Interaction::Grab,
        "project titles expose their existing drag gesture",
    );
    let mut dispatch = |event: Event, point: Point| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        messages
    };
    // A scrollable translates the cursor but not CursorMoved's raw position.
    // Jitter below the threshold must remain a click even after scrolling.
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    let jitter = Point::new(origin.x + 3.0, origin.y);
    let raw_jitter = Point::new(jitter.x, jitter.y - 100.0);
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved {
                position: raw_jitter
            }),
            jitter
        )
        .is_empty()
    );
    assert_eq!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            jitter
        ),
        vec![SidebarAction::ToggleProject(project_id(1))],
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    let raw_end = Point::new(end.x, end.y - 100.0);
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved { position: raw_end }),
            end
        )
        .is_empty()
    );
    assert_eq!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            end
        ),
        vec![SidebarAction::ReorderMember {
            project: project_id(9),
            source: SelectionRow::Worktree(
                project_id(9),
                WorktreeId::from_uuid(Uuid::from_u128(1))
            ),
            before: None
        }],
    );
    // A release outside the pane cancels instead of using a stale target.
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            origin
        )
        .is_empty()
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved { position: end }),
            end
        )
        .is_empty()
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            Point::new(-10.0, end.y),
        )
        .is_empty()
    );
}

#[test]
fn sticky_project_headers_share_displayed_hit_focus_and_push_off_bounds() {
    use cosmic::iced::{
        Event, Point, Rectangle, Vector,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    let renderer = headless_renderer();
    let sticky = row_interaction::StickyViewport::default();
    let header_id = Id::new("sticky-project-regression-header");
    let groups = (1..=2).map(|id| {
        let header = button::custom(design::body("Project"))
            .id(if id == 1 {
                header_id.clone()
            } else {
                Id::unique()
            })
            .name(format!("Sticky project {id}"))
            .width(240)
            .height(PROJECT_HEADER_HEIGHT)
            .on_press(SidebarAction::ToggleProject(project_id(id)));
        let member = button::custom(design::body("Worktree"))
            .width(240)
            .height(3.0 * PROJECT_HEADER_HEIGHT)
            .on_press(SidebarAction::OpenRepositoryPicker);
        RowInteraction::group(header.into(), member.into(), sticky.clone())
    });
    let mut element = RowInteraction::projects(
        widget::column::with_children(groups).into(),
        vec![Some(project_id(1)), Some(project_id(2))],
        true,
        sticky,
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(240.0, 512.0)),
    );
    // Use precisely the content-coordinate cursor/viewport and virtual scroll
    // offset supplied by iced's scrollable, without relying on a prior draw.
    let at = |offset| Layout::new(&node).with_virtual_offset(Vector::new(0.0, offset));
    let accessible_bounds = |element: &Element<'_, SidebarAction>, tree: &Tree, offset| {
        let accessible =
            element
                .as_widget()
                .a11y_nodes(at(offset), tree, mouse::Cursor::Unavailable);
        let bounds = |label| {
            accessible
                .root()
                .iter()
                .chain(accessible.children())
                .find(|node| node.node().label() == Some(label))
                .unwrap()
                .node()
                .bounds()
                .unwrap()
        };
        (bounds("Sticky project 1"), bounds("Sticky project 2"))
    };
    assert_eq!(accessible_bounds(&element, &tree, 64.0).0.y0, 0.0);
    let pushed = accessible_bounds(&element, &tree, 112.0);
    assert_eq!((pushed.0.y0, pushed.0.y1, pushed.1.y0), (-16.0, 16.0, 16.0));

    let mut dispatch = |event: Event, offset: f32, point: Point| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            at(offset),
            mouse::Cursor::Available(point),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::new(Point::new(0.0, offset), Size::new(240.0, 96.0)),
        );
        messages
    };
    for (offset, y, project) in [(64.0, 80.0, 1), (112.0, 120.0, 1), (112.0, 140.0, 2)] {
        let point = Point::new(100.0, y);
        assert!(
            dispatch(
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                offset,
                point
            )
            .is_empty()
        );
        assert_eq!(
            dispatch(
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                offset,
                point
            ),
            vec![SidebarAction::ToggleProject(project_id(project))],
            "the displayed header owns the click, not the worktree underneath",
        );
    }
    let origin = Point::new(100.0, 80.0);
    let end = Point::new(100.0, 150.0);
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            64.0,
            origin
        )
        .is_empty()
    );
    assert!(
        dispatch(
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(end.x, end.y - 64.0)
            }),
            64.0,
            end
        )
        .is_empty()
    );
    assert_eq!(
        dispatch(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            64.0,
            end
        ),
        vec![SidebarAction::ReorderProject {
            project: project_id(1),
            before: None
        }],
    );
    element.as_widget_mut().operate(
        &mut tree,
        at(64.0),
        &renderer,
        &mut operation::focusable::focus::<()>(header_id),
    );
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }),
        at(64.0),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &Rectangle::new(Point::new(0.0, 64.0), Size::new(240.0, 96.0)),
    );
    assert_eq!(messages, vec![SidebarAction::ToggleProject(project_id(1))]);
}

#[test]
fn context_rows_survive_opening_and_closing_a_modal() {
    let row = |modal: bool| {
        context_controls(
            widget::button::custom(design::body("Worktree"))
                .name("Worktree")
                .width(120)
                .height(32)
                .on_press_maybe((!modal).then_some(SidebarAction::OpenRepositoryPicker)),
            project_id(1),
            Some(WorktreeId::from_uuid(Uuid::from_u128(2))),
            modal,
            true,
            true,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            Some(1),
            RowOffers::default(),
        )
    };
    let renderer = headless_renderer();
    let viewport = cosmic::iced::Rectangle::with_size(Size::new(120.0, 32.0));
    let initial = row(false);
    let mut tree = Tree::new(&initial);
    // The upstream context menu's diff assumes Some(menu). Rebuilding a
    // mounted row with None panics when a dialog disables context actions.
    for modal in [true, true, false, false] {
        let mut next = row(modal);
        tree.diff(&mut next);
        let layout = next.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let accessible = next.as_widget().a11y_nodes(
            Layout::new(&layout),
            &tree,
            cosmic::iced::advanced::mouse::Cursor::Unavailable,
        );
        assert!(
            accessible
                .root()
                .iter()
                .chain(accessible.children())
                .any(|node| node.node().label() == Some("Worktree"))
        );
        assert_eq!(
            next.as_widget().mouse_interaction(
                &tree,
                Layout::new(&layout),
                cosmic::iced::mouse::Cursor::Available(cosmic::iced::Point::new(60.0, 16.0)),
                &viewport,
                &renderer,
            ),
            if modal {
                cosmic::iced::mouse::Interaction::None
            } else {
                cosmic::iced::mouse::Interaction::Pointer
            },
        );
    }
}

#[test]
fn no_two_controls_in_one_frame_share_an_identity() {
    // Two widgets carrying the same custom id are not a cosmetic clash.
    // The runtime keeps state for named widgets in a map keyed by that
    // name, and drains it before every diff: with a name repeated, one node
    // is handed nothing back, keeps the tag that says it is stateful, and
    // the next focus traversal or draw panics on the downcast. The header's
    // command for the selected project and that project's own row are the
    // pair that collided, so selection is part of the cross product.
    // More than one of everything: a constant id minted inside a
    // per-entity view renders once with a thin fixture and passes, so the
    // pane carries two projects, and the first has two worktrees and two
    // pull requests.
    let mut crowded = project();
    crowded.pull_requests.push(SidebarPullRequest::new(
        project_id(1),
        43,
        "Rename the pane".into(),
        Url::parse("https://github.com/example/cagents/pull/43").unwrap(),
        "main".into(),
        None,
        true,
        CheckStatus::Passing,
    ));
    let other = SidebarProject::new(
        project_id(4),
        RepositoryId(Uuid::from_u128(11)),
        "Orca".into(),
        "/repo/orca".into(),
        vec![worktree(5, "main", false)],
        vec![SidebarPullRequest::new(
            project_id(4),
            7,
            "Trim the deps".into(),
            Url::parse("https://github.com/example/orca/pull/7").unwrap(),
            "main".into(),
            Some("octocat".into()),
            false,
            CheckStatus::Passing,
        )],
    );
    let populated = vec![crowded, other];
    // With no project, a pane outside them all shares the list with the empty
    // or failed state.
    let outside = SidebarCard::new(
        CardId::from_uuid(Uuid::from_u128(106)),
        "Agent".into(),
        true,
        None,
        AttentionSummary::default(),
    );
    let selections = [
        None,
        Some(SidebarSelection::Project(project_id(1))),
        Some(SidebarSelection::Worktree {
            project_id: project_id(1),
            worktree_id: populated[0].worktrees[0].id,
        }),
        Some(SidebarSelection::PullRequest {
            project_id: project_id(1),
            number: 42,
        }),
    ];

    for mode in [SidebarMode::Compact, SidebarMode::Expanded] {
        // Every data state carries the projects it already had: a failed
        // refresh replaces the body and keeps the list, which is the state
        // the collision was found in.
        for data_state in [
            SidebarDataState::Ready,
            SidebarDataState::Loading,
            SidebarDataState::Error("git exited with status 128".to_owned()),
        ] {
            for (projects, other_folders) in [
                (Vec::new(), Vec::new()),
                (populated.clone(), Vec::new()),
                (Vec::new(), vec![outside.clone()]),
            ] {
                let model = SidebarModel {
                    mode,
                    data_state: data_state.clone(),
                    bots: SharedRevisioned::default(),
                    bot_list: BotList::default(),
                    projects: projects.into(),
                    unavailable_projects: SharedRevisioned::default(),
                    other_folders: other_folders.into(),
                    project_ranks: SharedRevisioned::default(),
                    source_control: None,
                    external_editors: SharedRevisioned::default(),
                    file_management: false,
                    device: None,
                    beside_start_page: false,
                    awaiting_device: false,
                    steward_queue: false,
                };
                for selection in &selections {
                    for controls_expanded in [false, true] {
                        let mut state = SidebarState::default();
                        state.nav.controls_expanded = controls_expanded;
                        state.nav.selection = *selection;

                        let element = view(&model, &state, mode, DEFAULT_EXPANDED_WIDTH, false);
                        let mut seen = BTreeSet::new();
                        for id in control_ids(&element) {
                            // Only named identities share the runtime's
                            // map; an unnamed widget gets a fresh unique
                            // id per instance, which `Display` renders as
                            // "Undefined" and which cannot collide.
                            if id == "Undefined" {
                                continue;
                            }
                            assert!(
                                seen.insert(id.clone()),
                                "{id} is rendered twice at {mode:?} \
                                     with {} project(s) and {} pane(s) \
                                     outside them, {data_state:?}, \
                                     selection {selection:?}, controls \
                                     {controls_expanded}",
                                model.projects.len(),
                                model.other_folders.len()
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn local_state_transitions_are_idempotent_and_scoped() {
    let id = project_id(1);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleProject(id));
    assert!(state.nav.collapsed_projects.contains(&id));
    state.apply(&SidebarAction::ToggleProject(id));
    assert!(!state.nav.collapsed_projects.contains(&id));

    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged(" Sidebar ".into()));
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(state.controls_expanded());
    assert_eq!(state.query(), " Sidebar ");
    assert_eq!(state.filter(), SidebarFilter::Attention);
}

#[test]
fn hiding_the_search_controls_ends_the_search_they_held() {
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("sidebar".into()));
    assert!(state.has_search_query());
    assert_eq!(state.saved_view().query, "sidebar");

    state.apply(&SidebarAction::ToggleControls);
    assert!(!state.controls_expanded());
    assert_eq!(state.query(), "");
    assert!(!state.has_search_query());

    // Attention keeps its own always-visible header toggle.
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::ToggleControls);
    assert_eq!(state.filter(), SidebarFilter::Attention);
    assert!(!state.has_search_query());
}

#[test]
fn a_hidden_query_is_neither_saved_nor_restored() {
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("kept".into()));
    let mut restored = SidebarState::default();
    restored.restore_view(state.saved_view());
    assert_eq!(restored.query(), "kept", "a visible search survives");

    // A view saved before hiding cleared the query.
    let legacy: SidebarView = serde_json::from_value(serde_json::json!({
        "query": "stale",
        "controls_expanded": false,
        "collapsed_projects": [],
        "selection": null,
    }))
    .unwrap();
    let mut restored = SidebarState::default();
    restored.restore_view(legacy);
    assert_eq!(restored.query(), "");
    assert_eq!(restored.saved_view().query, "");
}

/// The sidebar once had a Pull requests filter; it no
/// longer has. A view saved with it, the search
/// controls open or not, restores the rest of the view under All.
#[test]
fn a_saved_pull_request_filter_restores_as_all() {
    for controls_expanded in [false, true] {
        let saved: SidebarView = serde_json::from_value(serde_json::json!({
            "query": "kept",
            "controls_expanded": controls_expanded,
            "collapsed_projects": [],
            "selection": null,
            "filter": "PullRequests",
            "in_progress_collapsed": true,
        }))
        .unwrap();
        let mut restored = SidebarState::default();
        restored.restore_view(saved);
        assert_eq!(restored.filter(), SidebarFilter::All, "{controls_expanded}");
        assert!(restored.in_progress_collapsed(), "{controls_expanded}");
        assert_eq!(restored.controls_expanded(), controls_expanded);
    }
}

#[test]
fn the_search_toggle_is_lit_while_open_or_searching() {
    for (controls_expanded, query, filter, lit) in [
        (false, "", SidebarFilter::All, false),
        (false, "", SidebarFilter::Attention, false),
        (false, "  ", SidebarFilter::All, false),
        (true, "", SidebarFilter::All, true),
        // This cannot arise through the pane any more, but a state that
        // holds it must still show it.
        (false, "q", SidebarFilter::All, true),
    ] {
        let mut state = SidebarState::default();
        state.nav.controls_expanded = controls_expanded;
        state.nav.query = query.into();
        state.nav.filter = filter;
        assert_eq!(
            search_toggle_lit(&state),
            lit,
            "controls={controls_expanded} query={query:?} filter={filter:?}"
        );
    }
}

/// Reads `card` as the application does: with the channels holding it and
/// the rows the list draws right now.
fn read(state: &mut SidebarState, model: &SidebarModel, card: CardId, channels: Vec<ChannelId>) {
    let listed = visible_selection_rows(model, state, false);
    state.acknowledge_agent_update(
        card,
        &AttentionPlacement {
            channels,
            listed: &listed,
        },
    );
}

/// `card`'s run ended without its provider saying how. Unlike other news it
/// lists the row under Attention, until the user reads it.
fn observe_unknown_outcome(
    state: &mut SidebarState,
    card: CardId,
    project: ProjectId,
    worktree: WorktreeId,
) {
    state.observe_agent_update(card, project, worktree);
    end_without_outcome(state, card);
}

/// `card`'s unread update turns out to say nothing of how its run ended.
fn end_without_outcome(state: &mut SidebarState, card: CardId) {
    let mut concerns = state.update_concerns.clone();
    concerns.insert(card, UpdateConcern::Unconfirmed);
    state.set_update_concerns(concerns);
}

/// The accessible name of `row` while its one pane has such an update.
fn unknown_outcome_name(row: &str) -> String {
    let update = AttentionSummary::card(None, true, Some(UpdateConcern::Unconfirmed));
    format!("{row}, {}", update.description())
}

/// How many unread dots the rail draws in `element`: discs of the dot's size.
/// Its row's name says what it means. An operation reaches a group's header,
/// which the group's own layout node leaves out.
fn rail_unread_dots(mut element: Element<'_, SidebarAction>) -> usize {
    use cosmic::iced::advanced::widget::Operation;
    struct Dots(usize);
    impl Operation for Dots {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn container(&mut self, _: Option<&Id>, bounds: Rectangle) {
            self.0 += usize::from(bounds.size() == Size::new(rail::DOT, rail::DOT));
        }
    }
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(COMPACT_WIDTH, 2_000.0)),
    );
    let mut dots = Dots(0);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut dots);
    dots.0
}

/// Settles `card`'s waiting agent as the application does.
fn settle(state: &mut SidebarState, model: &SidebarModel, card: CardId) {
    let listed = visible_selection_rows(model, state, false);
    state.settle_waiting_agent(
        card,
        &AttentionPlacement {
            channels: Vec::new(),
            listed: &listed,
        },
    );
}

/// One open terminal pane per card, each scoped to its checkout, as the
/// workspace holds unchanneled panes.
/// One project's header and rows as the list draws them, without the
/// rest of the list, Working included.
fn project_section(
    model: &SidebarModel,
    state: &SidebarState,
    project: ProjectId,
    compact: bool,
) -> Element<'static, SidebarAction> {
    let projects = filtered_projects(model, state, compact);
    let entry = projects
        .iter()
        .find(|entry| entry.project.id == project)
        .expect("the list holds the project");
    project_view(
        entry,
        !state.nav.collapsed_projects.contains(&project),
        compact,
        state.drawn_selection(),
        false,
        row_interaction::StickyViewport::default(),
    )
}

/// Whether `element` draws the work spinner anywhere.
fn draws_work_spinner(element: &Element<'_, SidebarAction>) -> bool {
    fn contains(tree: &Tree, tag: cosmic::iced::advanced::widget::tree::Tag) -> bool {
        tree.tag == tag || tree.children.iter().any(|child| contains(child, tag))
    }
    let spinner = crate::ui_controls::activity_spinner::<SidebarAction>(
        f32::from(ROW_ICON_SIZE),
        design::activity_color,
    );
    contains(&Tree::new(element), spinner.as_widget().tag())
}

fn pane_workspace(panes: &[(CardId, &Path)]) -> Arc<crate::model::WorkspaceState> {
    Arc::new(crate::model::WorkspaceState {
        cards: panes
            .iter()
            .map(|(card, _)| compact_attention_terminal(*card))
            .collect::<Vec<_>>()
            .into(),
        card_scopes: panes
            .iter()
            .map(|(card, path)| (*card, path.to_path_buf()))
            .collect(),
        ..Default::default()
    })
}

#[test]
fn filtering_matches_descendants_and_attention_state() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SearchChanged("FIX-SIDEBAR".into()));
    let filtered = filtered_projects(&model, &state, false);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].worktrees.len(), 1);

    state.apply(&SidebarAction::SearchChanged(String::new()));
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(
        filtered_projects(&model, &state, false).is_empty(),
        "dirty files and failing checks need nobody"
    );
    let first = CardId::from_uuid(Uuid::from_u128(4));
    let second = CardId::from_uuid(Uuid::from_u128(5));
    let checkout = model.projects[0].worktrees[1].clone();
    let durable = pane_workspace(&[(first, &checkout.path), (second, &checkout.path)]);
    observe_unknown_outcome(&mut state, first, project_id(1), checkout.id);
    observe_unknown_outcome(&mut state, second, project_id(1), checkout.id);
    refresh_attention(&mut state, &mut model, &durable);
    let filtered = filtered_projects(&model, &state, false);
    assert!(filtered[0].worktrees.is_empty(), "no checkout rows");
    assert_eq!(filtered[0].cards.len(), 2);
    assert!(
        filtered[0]
            .cards
            .iter()
            .all(|card| card.checkout(&model.projects[0]) == Some("fix-sidebar"))
    );
    read(&mut state, &model, first, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(filtered_projects(&model, &state, false)[0].cards.len(), 2);
    read(&mut state, &model, second, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        filtered_projects(&model, &state, false)[0].cards.len(),
        2,
        "a row read under Attention stays listed"
    );
    state.apply(&SidebarAction::HideReadAttention);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(filtered_projects(&model, &state, false).is_empty());
}

/// Reading a row in the Attention list keeps it, and the project holding
/// it, where the pointer left them; it only recedes. The control closing
/// the list, or another filter, asks for a fresh list.
#[test]
fn attention_keeps_read_rows_listed_and_dimmed_until_hidden() {
    let renderer = headless_renderer();
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(30));
    let channel = |unread| {
        SidebarChannel::new(
            channel_id,
            "Investigate".into(),
            false,
            None,
            unread,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(
            None,
            unread,
            Some(UpdateConcern::Unconfirmed),
        ))
    };
    let mut entry = project();
    entry.channels.push(channel(true));
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let in_worktree = CardId::from_uuid(Uuid::from_u128(31));
    let in_channel = CardId::from_uuid(Uuid::from_u128(32));
    let card_row = SelectionRow::Card(in_worktree);
    let channel_row = SelectionRow::Channel(channel_id);
    let durable = pane_workspace(&[(in_worktree, &model.projects[0].worktrees[1].path)]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    observe_unknown_outcome(&mut state, in_worktree, project, worktree);
    state.observe_card_update(in_channel);
    end_without_outcome(&mut state, in_channel);
    refresh_attention(&mut state, &mut model, &durable);
    let listed = visible_selection_rows(&model, &state, false);
    assert_eq!(
        listed,
        vec![SelectionRow::Project(project), channel_row, card_row]
    );
    let read_names = |model: &SidebarModel, state: &SidebarState, compact: bool| {
        accessible_names(&renderer, project_list(model, state, compact, false))
            .into_iter()
            .filter(|name| name.ends_with(", read"))
            .count()
    };
    let hide = |model: &SidebarModel, state: &SidebarState, compact: bool, modal: bool| {
        frame_enter_presses(&renderer, project_list(model, state, compact, modal))
            .into_iter()
            .filter(|action| *action == SidebarAction::HideReadAttention)
            .count()
    };
    let pane_listing = |model: &SidebarModel, state: &SidebarState| {
        state.card_listing(&model.projects[0].panes[0])
    };
    for compact in [false, true] {
        assert_eq!(read_names(&model, &state, compact), 0);
        assert_eq!(hide(&model, &state, compact, false), 0, "nothing read yet");
    }

    read(&mut state, &model, in_worktree, Vec::new());
    read(&mut state, &model, in_channel, vec![channel_id]);
    refresh_attention(&mut state, &mut model, &durable);
    // The application derives channel unread from the cards it holds.
    model.projects[0].channels[0] = channel(false);
    assert_eq!(pane_listing(&model, &state), Listing::Read);
    assert_eq!(
        state.channel_listing(&model.projects[0].channels[0]),
        Listing::Read
    );
    assert_eq!(
        channel_ink(&model.projects[0].channels[0], Listing::Read),
        RowInk::Muted
    );
    for compact in [false, true] {
        assert_eq!(
            visible_selection_rows(&model, &state, compact),
            listed,
            "read rows hold their places, compact={compact}"
        );
        assert_eq!(
            read_names(&model, &state, compact),
            2,
            "both rows are drawn as read, compact={compact}"
        );
        assert_eq!(hide(&model, &state, compact, false), 1, "compact={compact}");
        assert_eq!(hide(&model, &state, compact, true), 0, "a dialog is up");
    }
    for compact in [false, true] {
        let names = accessible_names(&renderer, project_list(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name == "Hide handled"),
            "compact={compact}: {names:?}"
        );
    }

    // News arriving again draws the row as news, not as read.
    observe_unknown_outcome(&mut state, in_worktree, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(pane_listing(&model, &state), Listing::Live);
    assert_eq!(read_names(&model, &state, false), 1);
    read(&mut state, &model, in_worktree, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(pane_listing(&model, &state), Listing::Read);

    // The control drops the read rows and leaves the filter on.
    let retained = sidebar_props(&model, &state);
    let press = frame_enter_presses(&renderer, project_list(&model, &state, false, false))
        .into_iter()
        .find(|action| *action == SidebarAction::HideReadAttention)
        .expect("the hide control");
    state.apply(&press);
    assert_ne!(
        retained,
        sidebar_props(&model, &state),
        "dropping read rows redraws the list"
    );
    assert_eq!(state.nav.filter, SidebarFilter::Attention);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(filtered_projects(&model, &state, false).is_empty());
    assert_eq!(
        state.channel_listing(&model.projects[0].channels[0]),
        Listing::Live
    );

    // Leaving through All and coming back starts fresh too.
    observe_unknown_outcome(&mut state, in_worktree, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, in_worktree, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(filtered_projects(&model, &state, false).len(), 1);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    assert_eq!(
        pane_listing(&model, &state),
        Listing::Live,
        "only the Attention list dims read rows"
    );
    for compact in [false, true] {
        assert_eq!(hide(&model, &state, compact, false), 0);
    }
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    refresh_attention(&mut state, &mut model, &durable);
    assert!(filtered_projects(&model, &state, false).is_empty());
}

/// Only a row the list draws can shift when it goes, so only a drawn row
/// is kept. One hidden by the search or by its collapsed project would
/// otherwise surface later, dimmed, though the user never saw it read.
#[test]
fn attention_keeps_only_rows_it_is_drawing() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let card = CardId::from_uuid(Uuid::from_u128(60));
    let durable = pane_workspace(&[(card, &model.projects[0].worktrees[1].path)]);
    for hide in [
        SidebarAction::SearchChanged("no such row".into()),
        SidebarAction::ToggleProject(project),
    ] {
        let mut state = SidebarState::default();
        state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
        observe_unknown_outcome(&mut state, card, project, worktree);
        refresh_attention(&mut state, &mut model, &durable);
        assert!(visible_selection_rows(&model, &state, false).contains(&SelectionRow::Card(card)));
        state.apply(&hide);
        assert!(
            !visible_selection_rows(&model, &state, false).contains(&SelectionRow::Card(card)),
            "{hide:?}"
        );
        read(&mut state, &model, card, Vec::new());
        assert!(state.nav.retained_attention.is_empty(), "{hide:?}");
    }
}

/// A kept row whose channel or pane is gone is dropped, so a pane listed
/// again does not return already read.
#[test]
fn attention_forgets_kept_rows_whose_surface_is_gone() {
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(70));
    let mut entry = project();
    entry.channels.push(
        SidebarChannel::new(
            channel_id,
            "Investigate".into(),
            false,
            None,
            true,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(
            None,
            true,
            Some(UpdateConcern::Unconfirmed),
        )),
    );
    let other_project = SidebarProject::new(
        project_id(2),
        RepositoryId(Uuid::from_u128(20)),
        "Other".into(),
        "/repo/other".into(),
        Vec::new(),
        Vec::new(),
    );
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry, other_project]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let card = CardId::from_uuid(Uuid::from_u128(71));
    let card_row = SelectionRow::Card(card);
    let channel_row = SelectionRow::Channel(channel_id);
    let durable = pane_workspace(&[(card, &model.projects[0].worktrees[1].path)]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    observe_unknown_outcome(&mut state, card, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, card, vec![channel_id]);
    assert_eq!(
        state.nav.retained_attention,
        BTreeMap::from([(card_row, Listing::Read), (channel_row, Listing::Read)])
    );

    refresh_attention(&mut state, &mut model, &durable);
    state.prune_retained_attention(&model);
    assert_eq!(state.nav.retained_attention.len(), 2, "both still exist");
    // Channel identity survives a move between projects.
    let channel = model.projects[0].channels.pop().unwrap();
    model.projects[1].channels.push(channel);
    state.prune_retained_attention(&model);
    assert_eq!(state.nav.retained_attention.len(), 2, "the channel moved");

    // The pane closes.
    let closed = Arc::new(crate::model::WorkspaceState::default());
    refresh_attention(&mut state, &mut model, &closed);
    state.prune_retained_attention(&model);
    assert_eq!(
        state.nav.retained_attention,
        BTreeMap::from([(channel_row, Listing::Read)])
    );
    model.projects[1].channels.clear();
    state.prune_retained_attention(&model);
    assert!(state.nav.retained_attention.is_empty());
    // The same pane listed again is news, not something already read.
    observe_unknown_outcome(&mut state, card, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        state.card_listing(&model.projects[0].panes[0]),
        Listing::Live
    );
}

#[test]
fn attention_keeps_a_waiting_pane_visible_beside_a_working_pane() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let working = CardId::new();
    let waiting = CardId::new();
    let row = SelectionRow::Card(waiting);
    let path = model.projects[0].worktrees[1].path.clone();
    let durable = pane_workspace(&[(working, &path), (waiting, &path)]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let waiting_listing = |model: &SidebarModel, state: &SidebarState| {
        let card = model.projects[0]
            .panes
            .iter()
            .find(|card| card.id == waiting)
            .unwrap();
        state.card_listing(card)
    };
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    observe_unknown_outcome(&mut state, waiting, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, waiting, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(waiting_listing(&model, &state), Listing::Read);

    state.set_agent_activity(working, project, worktree, activity(ActivityState::Working));
    state.set_agent_activity(waiting, project, worktree, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        state.agent_activity(project, worktree),
        Some(ActivityState::Waiting),
        "the shared priority exposes waiting without changing live working panes"
    );
    assert_eq!(waiting_listing(&model, &state), Listing::Live);
    // The waiting pane needs the user; the working one only goes on.
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(project),
            row,
            SelectionRow::Card(working),
        ]
    );
    state.apply(&SidebarAction::ToggleProject(project));
    let collapsed = project_list(&model, &state, false, false);
    let collapsed_tree = Tree::new(&collapsed);
    assert!(
        collapsed_tree.find(&selection_row_focus_id(row)).is_none(),
        "the wait must be exposed by the header while its child is unmounted"
    );
    let collapsed_name = format!("{}, 2 worktrees", model.projects[0].chrome.heading_name);
    let names = accessible_names(&headless_renderer(), collapsed);
    assert!(
        names.contains(&format!("{collapsed_name}, 1 agent waiting for your input")),
        "the collapsed project button describes its waiting indicator: {names:?}"
    );
    // The working pane's own row, under Working, draws a spinner;
    // the project's header and rows must not.
    assert!(
        !draws_work_spinner(&project_section(&model, &state, project, false)),
        "the collapsed header must not mask the wait with a working spinner"
    );
    let mut all = state.clone();
    all.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    assert!(
        !draws_work_spinner(&project_section(&model, &all, project, false)),
        "All and Attention share the waiting priority"
    );
    // Its name says the same wait, which the header still marks there.
    let names = accessible_names(
        &headless_renderer(),
        project_section(&model, &all, project, false),
    );
    assert!(
        names.contains(&format!(
            "{collapsed_name}, 1 agent waiting for your input, 1 agent working"
        )),
        "{names:?}"
    );
    state.apply(&SidebarAction::ToggleProject(project));
    for compact in [false, true] {
        assert!(visible_selection_rows(&model, &state, compact).contains(&row));
    }
    state.apply(&SidebarAction::HideReadAttention);
    for compact in [false, true] {
        assert!(
            visible_selection_rows(&model, &state, compact).contains(&row),
            "a live wait cannot be hidden as read, compact={compact}"
        );
    }

    settle(&mut state, &model, waiting);
    state.set_agent_activity(waiting, project, worktree, activity(ActivityState::Idle));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(waiting_listing(&model, &state), Listing::Handled);
    assert!(visible_selection_rows(&model, &state, false).contains(&row));
    state.apply(&SidebarAction::HideReadAttention);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(!visible_selection_rows(&model, &state, false).contains(&row));
}

#[test]
fn attention_keeps_a_pane_whose_waiting_agent_was_answered() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let card = CardId::from_uuid(Uuid::from_u128(50));
    let durable = pane_workspace(&[(card, &model.projects[0].worktrees[1].path)]);
    let activity = |state| Activity::new(Provider::Claude, state);
    let listing = |model: &SidebarModel, state: &SidebarState| {
        state.card_listing(&model.projects[0].panes[0])
    };
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(card, project, worktree, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(filtered_projects(&model, &state, false)[0].cards.len(), 1);

    settle(&mut state, &model, card);
    state.set_agent_activity(card, project, worktree, activity(ActivityState::Working));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        filtered_projects(&model, &state, false)[0].cards.len(),
        1,
        "the answered pane stays where it was rather than moving to In progress"
    );
    assert!(in_progress_rows(&model, &state, false).is_empty());
    assert_eq!(
        listing(&model, &state),
        Listing::Handled,
        "the wait may have been answered elsewhere, so the row is not called read"
    );
    assert!(
        accessible_names(
            &headless_renderer(),
            project_list(&model, &state, false, false)
        )
        .iter()
        .any(|name| name.ends_with(", handled"))
    );

    // Its run ends, and reading how says the user has seen it.
    state.set_agent_activity(card, project, worktree, activity(ActivityState::Idle));
    observe_unknown_outcome(&mut state, card, project, worktree);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, card, Vec::new());
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(listing(&model, &state), Listing::Read);
    // A later wait that carries on does not take that back.
    state.set_agent_activity(card, project, worktree, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    settle(&mut state, &model, card);
    state.set_agent_activity(card, project, worktree, activity(ActivityState::Working));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(listing(&model, &state), Listing::Read);

    // Hidden, the working pane moves to Working.
    state.apply(&SidebarAction::HideReadAttention);
    refresh_attention(&mut state, &mut model, &durable);
    assert!(filtered_projects(&model, &state, false).is_empty());
    assert_eq!(
        in_progress_rows(&model, &state, false)
            .iter()
            .map(|row| row.row())
            .collect::<Vec<_>>(),
        vec![SelectionRow::Card(card)]
    );
    settle(&mut state, &model, card);
    assert!(
        state.nav.retained_attention.is_empty(),
        "an agent that was not waiting has no wait to settle"
    );
}

/// Rows whose only news is that an agent is working sit last, under
/// "Working", apart from everything that needs the user. The section
/// folds, stays folded across sessions, and keyboard order follows what
/// it draws.
#[test]
fn attention_lists_working_rows_last_under_in_progress() {
    use crate::agent::{Activity, ActivityState, Provider};
    let renderer = headless_renderer();
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(80));
    let mut entry = project();
    entry.channels.push(
        SidebarChannel::new(
            channel_id,
            "Investigate".into(),
            false,
            Some(ActivityState::Working),
            false,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(
            Some(ActivityState::Working),
            false,
            None,
        )),
    );
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let working = CardId::from_uuid(Uuid::from_u128(81));
    let waiting = CardId::from_uuid(Uuid::from_u128(82));
    let durable = pane_workspace(&[(working, &feature.path), (waiting, &main.path)]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        working,
        project,
        feature.id,
        activity(ActivityState::Working),
    );
    state.set_agent_activity(waiting, project, main.id, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    let needs_you = vec![SelectionRow::Project(project), SelectionRow::Card(waiting)];
    let in_progress = vec![
        SelectionRow::Channel(channel_id),
        SelectionRow::Card(working),
    ];
    for compact in [false, true] {
        assert_eq!(
            visible_selection_rows(&model, &state, compact),
            [needs_you.clone(), in_progress.clone()].concat(),
            "compact={compact}"
        );
    }
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    for name in [
        "Open pane Agent in main, 1 agent waiting for your input",
        "Working, 2 agents working",
        "Open channel Investigate in Cagents, 1 agent working",
        "Open pane Agent in Cagents › fix-sidebar, 1 agent working",
    ] {
        assert!(names.iter().any(|known| known == name), "{name}: {names:?}");
    }
    let working_is_open = |state: &SidebarState, compact| {
        accessible_buttons(project_list(&model, state, compact, false))
            .iter()
            .find(|node| node.label() == Some("Working, 2 agents working"))
            .inspect(|node| assert_eq!(node.description().unwrap_or_default(), ""))
            .and_then(|node| node.is_expanded())
    };
    assert_eq!(working_is_open(&state, false), Some(true));
    let compact = accessible_names(&renderer, project_list(&model, &state, true, false));
    assert!(
        compact
            .iter()
            .any(|name| name == "Working, 2 agents working"),
        "{compact:?}"
    );

    // Folding the section hides its rows from the list and the keyboard.
    let press = frame_enter_presses(&renderer, project_list(&model, &state, false, false))
        .into_iter()
        .find(|action| *action == SidebarAction::ToggleInProgress)
        .expect("the Working header");
    let expanded = sidebar_props(&model, &state);
    state.apply(&press);
    assert_ne!(expanded, sidebar_props(&model, &state), "folding redraws");
    for compact in [false, true] {
        assert_eq!(visible_selection_rows(&model, &state, compact), needs_you);
        let names = accessible_names(&renderer, project_list(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name == "Working, 2 agents working"),
            "compact={compact}: {names:?}"
        );
        assert_eq!(working_is_open(&state, compact), Some(false));
        // Folded, the Working rows are gone; the project header still
        // counts the work in its checkouts.
        assert!(
            !names
                .iter()
                .any(|name| name.starts_with("Open ") && name.ends_with(", 1 agent working")),
            "compact={compact}: {names:?}"
        );
    }
    let mut restored = SidebarState::default();
    restored.restore_view(state.saved_view());
    assert!(restored.in_progress_collapsed());
    let mut opened = state.clone();
    opened.apply(&SidebarAction::ToggleInProgress);
    restored.restore_view(opened.saved_view());
    assert!(
        !restored.in_progress_collapsed(),
        "the choice is remembered"
    );
    let legacy: SidebarView = serde_json::from_value(serde_json::json!({
        "query": "",
        "controls_expanded": false,
        "collapsed_projects": [],
        "selection": null,
        // Written for everyone while the section started open.
        "in_progress_collapsed": false,
    }))
    .unwrap();
    restored.restore_view(legacy);
    assert!(
        restored.in_progress_collapsed(),
        "the section starts folded"
    );
    state.apply(&SidebarAction::ToggleInProgress);

    // A working pane that comes to need the user moves up.
    state.set_agent_activity(
        working,
        project,
        feature.id,
        activity(ActivityState::Waiting),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let visible = visible_selection_rows(&model, &state, false);
    assert_eq!(
        in_progress_rows(&model, &state, false)
            .iter()
            .map(|row| row.row())
            .collect::<Vec<_>>(),
        vec![SelectionRow::Channel(channel_id)]
    );
    assert_eq!(visible.last(), Some(&SelectionRow::Channel(channel_id)));
    assert!(visible[..visible.len() - 1].contains(&SelectionRow::Card(working)));

    // Pane rows are opened, never selected.
    state.select_rows(
        SelectionRow::Channel(channel_id),
        SelectionIntent::Toggle,
        &visible,
    );
    state.select_rows(
        SelectionRow::Card(working),
        SelectionIntent::Toggle,
        &visible,
    );
    state.select_rows(
        SelectionRow::Card(waiting),
        SelectionIntent::Range { extend: true },
        &visible,
    );
    assert_eq!(
        state.selected_rows(&visible),
        vec![SelectionRow::Channel(channel_id)]
    );
}

/// Every text the element draws, with where it draws it.
fn drawn_texts(mut element: Element<'_, SidebarAction>, width: f32) -> Vec<(String, Rectangle)> {
    use cosmic::iced::advanced::widget::Operation;
    #[derive(Default)]
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let renderer = headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(width, 2_000.0)),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
    texts.0
}

/// The Attention list's main section lists a row for what needs the
/// user, and its indicator says which. A row whose news needs the user while
/// another of its agents works shows the news: the spinner means Working there.
/// All ranks them the same way: only plain unread news comes after work.
#[test]
fn attention_rows_show_why_they_are_listed_never_the_work_spinner() {
    use crate::agent::{Activity, ActivityState, Provider};
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(85));
    // One of its agents works beside one whose run ended without an outcome.
    let mut both = AttentionSummary::card(None, true, Some(UpdateConcern::Unconfirmed));
    both.add(AttentionSummary::card(
        Some(ActivityState::Working),
        false,
        None,
    ));
    let mut entry = project();
    entry.channels.push(
        SidebarChannel::new(
            channel_id,
            "TLS renewals".into(),
            false,
            Some(ActivityState::Working),
            true,
            1,
            true,
            1,
        )
        .with_attention(both),
    );
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let project = project_id(1);
    let feature = model.projects[0].worktrees[1].clone();
    let busy = CardId::from_uuid(Uuid::from_u128(86));
    let ended = CardId::from_uuid(Uuid::from_u128(87));
    let durable = pane_workspace(&[(ended, &feature.path), (busy, &feature.path)]);
    let mut state = expanded_worktree_state();
    state.observe_agent_update(busy, project, feature.id);
    observe_unknown_outcome(&mut state, ended, project, feature.id);
    state.set_agent_activity(
        busy,
        project,
        feature.id,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    assert!(!draws_work_spinner(&project_section(
        &model, &state, project, false
    )));

    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    // Finished news beside its work is not a reason to list a pane, so the
    // busy one is under Working.
    let in_progress = |model: &SidebarModel, state: &SidebarState| {
        in_progress_rows(model, state, false)
            .into_iter()
            .map(InProgressRow::row)
            .collect::<Vec<_>>()
    };
    assert_eq!(in_progress(&model, &state), vec![SelectionRow::Card(busy)]);
    for compact in [false, true] {
        assert_eq!(
            visible_selection_rows(&model, &state, compact),
            vec![
                SelectionRow::Project(project),
                SelectionRow::Channel(channel_id),
                SelectionRow::Card(ended),
                SelectionRow::Card(busy),
            ],
            "compact={compact}"
        );
        assert!(
            !draws_work_spinner(&project_section(&model, &state, project, compact)),
            "compact={compact}"
        );
    }
    let names = accessible_names(
        &headless_renderer(),
        project_section(&model, &state, project, false),
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| name.ends_with(", 1 unread chat"))
            .count(),
        2,
        "each row says its news instead: {names:?}"
    );
    // Folded, the header gives the same reason.
    state.apply(&SidebarAction::ToggleProject(project));
    let header = project_section(&model, &state, project, false);
    assert!(!draws_work_spinner(&header));
    let names = accessible_names(&headless_renderer(), header);
    let folded = format!(
        "{}, 1 channel, 2 worktrees, ",
        model.projects[0].chrome.heading_name
    );
    assert!(
        names.iter().any(|name| name.starts_with(&folded)
            && name.contains("unread chat")
            && !name.contains("working")),
        "{names:?}"
    );
    // In All, too, the folded header's unread mark stands for the work
    // under it, and its tooltip still counts the agents working.
    let mut all = state.clone();
    all.acknowledge_agent_update(ended, &AttentionPlacement::default());
    all.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    let summary = all.project_attention(project);
    assert!(summary.working != 0 && summary.unread != 0);
    assert!(summary.description().contains("working"));
    assert!(!draws_work_spinner(&project_section(
        &model, &all, project, false
    )));
    state.apply(&SidebarAction::ToggleProject(project));

    // Read, the pane is kept in place with no news to give, and Working
    // never takes it: its next turn shows on its own row.
    read(&mut state, &model, ended, Vec::new());
    state.set_agent_activity(
        ended,
        project,
        feature.id,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(in_progress(&model, &state), vec![SelectionRow::Card(busy)]);
    assert!(visible_selection_rows(&model, &state, false).contains(&SelectionRow::Card(ended)));
    let kept = model.projects[0]
        .panes
        .iter()
        .find(|card| card.id == ended)
        .unwrap();
    assert!(draws_work_spinner(&card_view(
        Some(&model.projects[0]),
        kept,
        &state.nav,
        state.drawn_followed_card(),
        false,
        false,
    )));
}

/// Two working panes in one project read apart: each Working row
/// names the project and the checkout its pane runs in, and is drawn as
/// every other row is, its kind first and its work in the indicator slot,
/// where the header keeps its count too.
#[test]
fn in_progress_rows_say_where_they_are() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let root = CardId::from_uuid(Uuid::from_u128(87));
    let linked = CardId::from_uuid(Uuid::from_u128(88));
    let durable = pane_workspace(&[(root, &main.path), (linked, &feature.path)]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for (card, worktree) in [(root, main.id), (linked, feature.id)] {
        state.set_agent_activity(card, project, worktree, activity(ActivityState::Working));
    }
    refresh_attention(&mut state, &mut model, &durable);
    let renderer = headless_renderer();
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    for name in [
        format!(
            "Open pane Agent in Cagents › {}, 1 agent working",
            main.label()
        ),
        format!(
            "Open pane Agent in Cagents › {}, 1 agent working",
            feature.label()
        ),
        "Working, 2 agents working".to_owned(),
    ] {
        assert!(names.contains(&name), "{name}: {names:?}");
    }

    let rows = in_progress_rows(&model, &state, false);
    let section =
        || in_progress_section(&rows, &state.nav, state.drawn_followed_card(), false, false);
    let mut element = section();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(260.0, 2_000.0)),
    );
    let mut grid = Vec::new();
    navigation_rows(Layout::new(&node), &mut grid);
    assert_eq!(grid.len(), 3, "the header and two rows");
    let status = grid[0].1[2];
    let chevron = grid[0].1[3];
    let count = drawn_texts(section(), 260.0)
        .into_iter()
        .find(|(text, _)| text == "2")
        .expect("the header's count")
        .1;
    let label = grid[0].1[1];
    assert!(
        label.contains(count.center()) && count.x + count.width <= status.x,
        "the count follows the label, as the Worktrees header's does: {count:?} in {label:?}"
    );
    assert!(
        chevron.x >= status.x + status.width,
        "disclosure chevron sits on the right: {chevron:?} after {status:?}"
    );
    // The header's disclosure chevron sits at the trailing edge where its
    // rows' spinners end.
    for (_, slots) in &grid[1..] {
        assert_eq!(
            slots[2].x + slots[2].width,
            chevron.x + chevron.width,
            "one trailing column"
        );
        assert_eq!(slots[2].width, ROW_STATUS_WIDTH);
    }
    assert!(draws_work_spinner(&section()));

    state.set_agent_activity(root, project, main.id, activity(ActivityState::Idle));
    refresh_attention(&mut state, &mut model, &durable);
    let names = accessible_names(&renderer, project_list(&model, &state, false, false));
    assert!(
        names.iter().any(|name| name == "Working, 1 agent working"),
        "{names:?}"
    );
}

#[test]
fn in_progress_and_pane_rows_carry_provider_marks() {
    use crate::agent::standing::Standing;
    use crate::agent::{Activity, ActivityState, Provider};
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(190));
    let mut members = ChannelMembers::default();
    members.add_lead(ChannelMember::Agent(Provider::Claude, Standing::Working));
    members.add(ChannelMember::Agent(Provider::Codex, Standing::Working));
    let mut entry = project();
    entry.channels.push(
        SidebarChannel::new(
            channel_id,
            "Release prep".into(),
            false,
            Some(ActivityState::Working),
            false,
            2,
            true,
            1,
        )
        .with_members(members)
        .with_attention(AttentionSummary::card(
            Some(ActivityState::Working),
            false,
            None,
        )),
    );
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let card = CardId::from_uuid(Uuid::from_u128(191));
    let durable = pane_workspace(&[(card, &main.path)]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        card,
        project,
        main.id,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);

    // Unchanneled pane row preserves the provider of its live agent.
    assert_eq!(
        model.projects[0]
            .panes
            .iter()
            .find(|pane| pane.id == card)
            .and_then(|pane| pane.provider),
        Some(Provider::Codex)
    );

    // Working channel row renders its members' counted mark rather than a
    // generic channel icon.
    let rows = in_progress_rows(&model, &state, false);
    let section = in_progress_section(&rows, &state.nav, state.drawn_followed_card(), false, false);
    let texts: Vec<String> = drawn_texts(section, 260.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    // Header has count "2" (2 working rows) AND the channel's member mark has
    // its own count badge "2".
    assert!(
        texts.iter().filter(|text| *text == "2").count() >= 2,
        "{texts:?}"
    );

    // Changing a plain terminal's live agent provider without changing its
    // attention summary still invalidates the cached attention projection.
    state.set_agent_activity(
        card,
        project,
        main.id,
        Activity::new(Provider::Claude, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        model.projects[0]
            .panes
            .iter()
            .find(|pane| pane.id == card)
            .and_then(|pane| pane.provider),
        Some(Provider::Claude)
    );
    state.set_card_activity(
        card,
        Activity::new(Provider::Antigravity, ActivityState::Idle),
    );
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        model.projects[0]
            .panes
            .iter()
            .find(|pane| pane.id == card)
            .and_then(|pane| pane.provider),
        Some(Provider::Antigravity)
    );
    state.clear_agent_activity(card);
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(
        model.projects[0]
            .panes
            .iter()
            .find(|pane| pane.id == card)
            .and_then(|pane| pane.provider),
        None
    );
}

/// A pane row matches a search for the checkout it runs in, as that
/// checkout's own row did, in both sections of the Attention list.
#[test]
fn attention_search_finds_pane_rows_by_their_checkout() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let waiting = CardId::from_uuid(Uuid::from_u128(89));
    let working = CardId::from_uuid(Uuid::from_u128(90));
    let durable = pane_workspace(&[(waiting, &feature.path), (working, &feature.path)]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        waiting,
        project,
        feature.id,
        activity(ActivityState::Waiting),
    );
    state.set_agent_activity(
        working,
        project,
        feature.id,
        activity(ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let everything = vec![
        SelectionRow::Project(project),
        SelectionRow::Card(waiting),
        SelectionRow::Card(working),
    ];
    assert_eq!(visible_selection_rows(&model, &state, false), everything);
    state.apply(&SidebarAction::SearchChanged(feature.label().to_owned()));
    assert_eq!(visible_selection_rows(&model, &state, false), everything);
    state.apply(&SidebarAction::SearchChanged(main.label().to_owned()));
    assert!(visible_selection_rows(&model, &state, false).is_empty());
}

/// The title is what tells two rows apart, so the place beside it gives
/// way first, a search highlight in the title included.
#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "its widths assume the development host's fonts, not the release sandbox's"
)]
fn a_highlighted_title_keeps_its_width_and_its_place_gives_way() {
    let title = "Review agent";
    let natural = drawn_texts(
        search_text(
            title,
            "review",
            child_row_text_size(),
            theme::Text::Default,
            TitleWeight::Row,
        )
        .into(),
        2000.0,
    )[0]
    .1
    .width
    .ceil();
    let place = "fix-sidebar-and-a-long-checkout-name";
    let width = natural + 40.0;
    for query in ["", "review"] {
        let texts = drawn_texts(
            titled_label(title, Some(place), query, RowInk::Full, TitleWeight::Row),
            width,
        );
        let (_, bounds) = texts
            .iter()
            .find(|(text, _)| text.starts_with(" · "))
            .expect("the place");
        assert!(
            bounds.x >= natural - 1.0 || query.is_empty(),
            "query={query:?}: the title keeps {natural}, place at {bounds:?}"
        );
        assert!(
            bounds.x + bounds.width <= width + 0.5,
            "query={query:?}: the place fades within the row: {bounds:?}"
        );
        assert!(bounds.width < 45.0, "query={query:?}: {bounds:?}");
    }
}

/// An agent whose turn waits for its background is listed under Working, so
/// the header counts it: a list of one said "0 agents working".
#[test]
fn the_working_header_counts_agents_waiting_for_their_background() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let feature = model.projects[0].worktrees[1].clone();
    let waiting = CardId::from_uuid(Uuid::from_u128(91));
    let durable = pane_workspace(&[(waiting, &feature.path)]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        waiting,
        project,
        feature.id,
        Activity::new(Provider::Claude, ActivityState::Background),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let renderer = headless_renderer();
    for compact in [false, true] {
        let names = accessible_names(&renderer, project_list(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name == "Working, 1 agent working"),
            "compact={compact}: {names:?}"
        );
    }
}

/// A search lists its matches whether or not their project is folded, so
/// nothing offers to fold them: the press would show only once the search
/// ends. The project's name opens the project instead.
#[test]
fn a_search_offers_nothing_to_fold() {
    let renderer = headless_renderer();
    let mut entry = display_project();
    let id = entry.id;
    let folds = |action: &SidebarAction| {
        matches!(
            action,
            SidebarAction::ToggleProject(_) | SidebarAction::ToggleWorktrees(_)
        )
    };
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleControls);
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    let presses = |model: &SidebarModel, state: &SidebarState, compact| {
        frame_enter_presses(&renderer, project_list(model, state, compact, false))
    };
    assert!(!heading_opens(&entry, &state));
    for compact in [false, true] {
        assert!(presses(&model, &state, compact).iter().any(folds));
    }

    state.apply(&SidebarAction::SearchChanged("cagents".into()));
    assert!(heading_opens(&entry, &state));
    let open = project_heading_action(&entry, &state).unwrap();
    for compact in [false, true] {
        let actions = presses(&model, &state, compact);
        assert!(!actions.iter().any(folds), "compact={compact}: {actions:?}");
        assert!(actions.contains(&open), "compact={compact}: {actions:?}");
    }

    // One that could not be read is read again: there is nothing to open.
    entry.unreachable = Some("No folder found at /repo/cagents".into());
    let retry = project_heading_action(&entry, &state).unwrap();
    let SidebarAction::ActivateRow(activation) = &retry else {
        panic!("a heading activates its row: {retry:?}");
    };
    assert!(!activation.opens_workspace());
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let current = activation.resolve(&model).unwrap();
    assert!(matches!(
        activation.heading_action(&current),
        Some(SidebarAction::RefreshProject { project_id, .. }) if project_id == id
    ));
}

/// A search whose only matches are working rows shows them under In
/// progress with no "No matches" above them, while an empty Attention
/// list with no search still says nothing needs the user.
#[test]
fn attention_search_matching_only_in_progress_rows_shows_no_empty_state() {
    use crate::agent::{Activity, ActivityState, Provider};
    use cosmic::iced::advanced::widget::Operation;
    #[derive(Default)]
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&Id>, _: Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let texts = |model: &SidebarModel, state: &SidebarState| {
        let renderer = headless_renderer();
        let mut element = project_list(model, state, false, false);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 2_000.0)),
        );
        let mut texts = Texts::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
        texts.0
    };
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let feature = model.projects[0].worktrees[1].clone();
    let working = CardId::from_uuid(Uuid::from_u128(91));
    // A title nothing else in the list contains, the project included.
    let mut pane = compact_attention_terminal(working);
    pane.title = "Flaky retry".into();
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![pane].into(),
        card_scopes: [(working, feature.path.clone())].into_iter().collect(),
        ..Default::default()
    });
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        working,
        project,
        feature.id,
        Activity::new(Provider::Codex, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    let idle = texts(&model, &state);
    assert!(idle.iter().any(|text| text == "Working"), "{idle:?}");
    assert!(!idle.iter().any(|text| text == "No matches"), "{idle:?}");

    let title = "flaky";
    state.apply(&SidebarAction::SearchChanged(title.into()));
    assert!(filtered_projects(&model, &state, false).is_empty());
    assert_eq!(
        in_progress_rows(&model, &state, false)
            .iter()
            .map(|row| row.row())
            .collect::<Vec<_>>(),
        vec![SelectionRow::Card(working)],
        "{title} matches the working pane"
    );
    let searched = texts(&model, &state);
    assert!(
        searched.iter().any(|text| text == "Working"),
        "{searched:?}"
    );
    assert!(
        !searched
            .iter()
            .any(|text| text == "No matches" || text == "Clear search"),
        "the matches are not contradicted: {searched:?}"
    );

    state.apply(&SidebarAction::SearchChanged("no such row".into()));
    assert!(in_progress_rows(&model, &state, false).is_empty());
    let unmatched = texts(&model, &state);
    assert!(
        unmatched.iter().any(|text| text == "No matches"),
        "{unmatched:?}"
    );
}

#[test]
fn reading_outside_attention_retains_nothing() {
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let worktree = model.projects[0].worktrees[1].id;
    let card = CardId::from_uuid(Uuid::from_u128(40));
    let channel = ChannelId::from_uuid(Uuid::from_u128(41));
    // Even rows the list draws are not kept outside Attention.
    let listed = [SelectionRow::Card(card), SelectionRow::Channel(channel)];
    let everywhere = AttentionPlacement {
        channels: vec![channel],
        listed: &listed,
    };
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    state.observe_agent_update(card, project, worktree);
    state.acknowledge_agent_update(card, &everywhere);
    assert!(!state.has_card_update(card));
    assert!(state.nav.retained_attention.is_empty());
}

#[test]
fn sidebar_search_matches_unicode_case_in_each_row_type() {
    let worktree = SidebarWorktree::new(
        WorktreeId::new(),
        "/repo/equipe".into(),
        Some("Équipe".into()),
        false,
        false,
        None,
        None,
        None,
    );
    let mut project = SidebarProject::new(
        project_id(1),
        RepositoryId(Uuid::new_v4()),
        "Überblick".into(),
        "/repo/plain".into(),
        vec![worktree],
        Vec::new(),
    );
    project.channels.push(SidebarChannel::new(
        ChannelId::new(),
        "München".into(),
        false,
        None,
        false,
        0,
        false,
        1,
    ));
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project]);
    let mut state = SidebarState::default();

    state.apply(&SidebarAction::SearchChanged("überblick".into()));
    assert_eq!(filtered_projects(&model, &state, false).len(), 1);
    state.apply(&SidebarAction::SearchChanged("équipe".into()));
    assert_eq!(
        filtered_projects(&model, &state, false)[0].worktrees.len(),
        1
    );
    state.apply(&SidebarAction::SearchChanged("münchen".into()));
    assert_eq!(
        filtered_projects(&model, &state, false)[0].channels.len(),
        1
    );
    assert_eq!(fold("ΟΣ"), fold("ος"), "final sigma must case-fold");
    assert_eq!(fold("Straße"), fold("STRASSE"), "full folds can expand");
}

#[test]
fn project_header_actions_are_independent_and_attention_can_be_cleared() {
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SearchChanged("main".into()));
    for compact in [false, true] {
        let actions = frame_enter_presses(
            &renderer,
            header(
                &model,
                &state,
                compact,
                false,
                false,
                &crate::settings::KeyboardShortcuts::default(),
            ),
        );
        assert_eq!(
            actions,
            vec![
                SidebarAction::SetFilter(SidebarFilter::Attention),
                SidebarAction::ToggleCheckouts,
                SidebarAction::ToggleControls,
                SidebarAction::OpenRepositoryPicker,
            ]
        );
        state.apply(&actions[0]);
        let actions = frame_enter_presses(
            &renderer,
            header(
                &model,
                &state,
                compact,
                false,
                false,
                &crate::settings::KeyboardShortcuts::default(),
            ),
        );
        assert_eq!(actions[0], SidebarAction::SetFilter(SidebarFilter::All));
        state.apply(&actions[0]);
        assert_eq!(state.query(), "main", "attention does not overwrite search");
        assert!(
            frame_enter_presses(
                &renderer,
                header(
                    &model,
                    &state,
                    compact,
                    false,
                    true,
                    &crate::settings::KeyboardShortcuts::default()
                )
            )
            .is_empty()
        );
    }
}

#[test]
fn the_first_row_leaves_the_window_controls_their_corner() {
    use cosmic::iced::advanced::widget::Operation;
    struct Find(widget::Id, Option<Rectangle>);
    impl Operation for Find {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            bounds: Rectangle,
            _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            if id == Some(&self.0) {
                self.1 = Some(bounds);
            }
        }
    }
    let renderer = headless_renderer();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    // Where a control of a pane `width` wide is laid out.
    let place = |compact: bool, width: f32, controls: Option<WindowControls>, id: Id| {
        // Padded as the pane pads it.
        let mut element = Element::from(
            widget::container(utilities(compact, width, false, &shortcuts, controls))
                .padding([0.0, space::XS]),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 400.0)),
        );
        let mut found = Find(id, None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut found);
        found.1.expect("the control is laid out")
    };
    let toggle = || Id::new("command.toggle-projects");
    // The first control: settings in the expanded row, and the projects
    // toggle atop the rail.
    let first = |compact: bool, controls| {
        let id = if compact {
            toggle()
        } else {
            stable_id("settings")
        };
        place(compact, DEFAULT_EXPANDED_WIDTH, controls, id)
    };
    let controls = WindowControls {
        width: 76.0,
        height: 30.0,
        edge: WindowControlsEdge::Leading,
    };
    let (bare, kept) = (first(false, None), first(false, Some(controls)));
    assert!(bare.x < controls.width, "{bare:?}");
    assert_eq!((kept.x, kept.y), (controls.width, bare.y));
    let (bare, kept) = (first(true, None), first(true, Some(controls)));
    assert!(bare.y < controls.height, "{bare:?}");
    assert_eq!((kept.x, kept.y), (bare.x, controls.height));

    // With no room for the row beside them, as where a small interface makes
    // them wide, the toggle keeps the corner's row and settings goes beneath.
    let controls = WindowControls {
        width: 110.0,
        ..controls
    };
    let narrow = |id| place(false, EXPANDED_WIDTH_MIN, Some(controls), id);
    let toggle = narrow(toggle());
    assert!(toggle.x >= controls.width && toggle.x + toggle.width <= EXPANDED_WIDTH_MIN);
    assert_eq!(toggle.width, design::PRIMARY_CONTROL_SIZE);
    let settings = narrow(stable_id("settings"));
    assert!(settings.x < controls.width && settings.y >= toggle.y + toggle.height);
}

#[test]
fn projects_header_keeps_its_controls_whole_within_the_minimum_width() {
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let state = SidebarState::default();
    let shortcuts = crate::settings::KeyboardShortcuts {
        toggle_projects: vec!["Alt+B".into()],
        ..crate::settings::KeyboardShortcuts::default()
    };
    for loading in [false, true] {
        let mut element = header(
            &model,
            &state,
            false,
            loading,
            false,
            &crate::settings::KeyboardShortcuts::default(),
        );
        let mut tree = Tree::new(&element);
        // The sidebar adds another four pixels of padding on each side.
        let width = EXPANDED_WIDTH_MIN - 8.0;
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, HEADER_HEIGHT)),
        );
        assert!(node.children()[0].bounds().height <= HEADER_HEIGHT / 2.0);
        for child in node.children() {
            assert!(child.bounds().x + child.bounds().width <= width);
        }
        for control in node.children().iter().rev().take(4) {
            assert_eq!(control.bounds().width, design::PRIMARY_CONTROL_SIZE);
        }
        // The tooltip's title names the control; its shortcut describes it.
        assert!(
            accessible_descriptions(
                &renderer,
                utilities(false, DEFAULT_EXPANDED_WIDTH, false, &shortcuts, None)
            )
            .contains(&(
                "Hide Projects sidebar".to_owned(),
                crate::interaction::printed_here("Shortcut: Alt B", "Shortcut: Option B")
                    .to_owned()
            ))
        );
    }
}

/// The buttons an element publishes to a screen reader, radio buttons among
/// them, in tree order.
fn accessible_buttons(
    mut element: Element<'_, SidebarAction>,
) -> Vec<iced_accessibility::accesskit::Node> {
    use iced_accessibility::accesskit::Role;

    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &headless_renderer(),
        &layout::Limits::new(Size::ZERO, Size::new(1280.0, 4_000.0)),
    );
    let nodes = element.as_widget().a11y_nodes(
        Layout::new(&node),
        &tree,
        cosmic::iced::advanced::mouse::Cursor::Unavailable,
    );
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        .filter(|node| matches!(node.role(), Role::Button | Role::RadioButton))
        .cloned()
        .collect()
}

/// A heading that folds its project and the chevron beside it do one thing,
/// so Tab stops once. With nothing to fold the heading opens the project, and
/// the chevron keeps the stop that is then its own.
#[test]
fn a_chevron_is_a_tab_stop_only_where_its_heading_does_not_fold() {
    #[derive(Default)]
    struct Stops(Vec<(Id, bool)>);
    impl cosmic::iced::advanced::widget::Operation for Stops {
        fn traverse(
            &mut self,
            visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
        ) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            state: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            self.0
                .extend(id.cloned().map(|id| (id, state.is_focus_stop())));
        }
    }

    let renderer = headless_renderer();
    let folding = display_project();
    let mut alone = display_project();
    alone.channels.clear();
    alone.worktrees.truncate(1);
    for (project, folds) in [(folding, true), (alone, false)] {
        let heading = project.chrome.open_id.clone();
        let chevron = project.chrome.toggle_id.clone();
        let model = SidebarModel::ready(SidebarMode::Expanded, vec![project]);
        let mut element = project_list(&model, &expanded_worktree_state(), false, false);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 4_000.0)),
        );
        let mut stops = Stops::default();
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut stops);
        let stop = |wanted: &Id| {
            stops
                .0
                .iter()
                .find(|(id, _)| id == wanted)
                .map(|(_, stop)| *stop)
        };
        assert_eq!(stop(&heading), Some(true), "folds: {folds}");
        assert_eq!(stop(&chevron), Some(!folds), "folds: {folds}");
    }
}

/// A row that folds what is under it says whether it is open, and its name
/// stays the same.
#[test]
fn rows_that_fold_say_whether_they_are_open() {
    fn open(element: Element<'_, SidebarAction>, name: &str) -> Option<bool> {
        let buttons = accessible_buttons(element);
        let button = buttons
            .iter()
            .find(|node| node.label().is_some_and(|label| label.starts_with(name)))
            .unwrap_or_else(|| {
                let names: Vec<_> = buttons.iter().map(|node| node.label()).collect();
                panic!("{name}: {names:?}")
            });
        // Heard after "expanded", its tip's "Collapse" would only repeat that.
        let described = button.description().unwrap_or_default();
        for word in ["Expand", "Collapse"] {
            assert!(!described.contains(word), "{name}: {described}");
        }
        button.is_expanded()
    }

    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let project = model.projects[0].id;
    for compact in [false, true] {
        let mut state = SidebarState::default();
        state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Grouped);
        let heading = if compact {
            "Cagents"
        } else {
            "Project Cagents"
        };
        let list = |state: &SidebarState| project_list(&model, state, compact, false);
        let group = state.nav.worktree_group_expanded(&model.projects[0]);
        assert_eq!(open(list(&state), "Worktrees (1)"), Some(group));
        state.apply(&SidebarAction::ToggleWorktrees(project));
        assert_eq!(open(list(&state), "Worktrees (1)"), Some(!group));
        assert_eq!(open(list(&state), heading), Some(true), "{compact}");
        state.apply(&SidebarAction::ToggleProject(project));
        assert_eq!(open(list(&state), heading), Some(false), "{compact}");
    }

    let model = panel_model();
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    let git = |state: &SidebarState| {
        ["Staged", "Folder src"]
            .map(|name| open(git_inspector_panel(&model, state, false).body, name))
    };
    assert_eq!(git(&state), [Some(true), Some(true)]);
    // Conflicts, drawn first, has a folder of the same name.
    state.apply(&SidebarAction::ToggleChangeDirectory {
        key: main_key(),
        scope: ChangeTreeScope::Area(ChangeArea::Conflict),
        path: repo_path("src"),
        innermost: repo_path("src"),
    });
    state.apply(&SidebarAction::ToggleSection {
        key: main_key(),
        section: PanelSection::Staged,
    });
    assert_eq!(git(&state), [Some(false), Some(false)]);

    let files = |state: &SidebarState| {
        open(
            files_inspector_panel(&model, state, false).body,
            "Folder src",
        )
    };
    assert_eq!(files(&state), Some(false));
    state.apply(&SidebarAction::ToggleDirectory {
        key: main_key(),
        path: repo_path("src"),
    });
    assert_eq!(files(&state), Some(true));
}

/// What concerns every bot has no row, so the heading says where one is, as it
/// does for a bot whose row is folded away.
#[test]
fn the_bots_heading_marks_a_place_that_has_no_row() {
    let marked = |bots: Vec<SidebarBot>, folded: bool, among: bool, mode: SidebarMode| {
        let mut model = SidebarModel::ready(mode, vec![project()]);
        model.set_bots(bots);
        let mut state = SidebarState::default();
        state.nav.bots_collapsed = folded;
        state.set_among_bots(among);
        accessible_buttons(view(&model, &state, mode, DEFAULT_EXPANDED_WIDTH, false))
            .iter()
            .filter(|node| node.is_selected() == Some(true))
            .filter_map(|node| node.label().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let bot = |selected| SidebarBot {
        id: uuid::Uuid::from_u128(20),
        name: "WhatsApp".into(),
        pinned: true,
        enabled: true,
        selected,
        ..Default::default()
    };
    for mode in [SidebarMode::Expanded, SidebarMode::Compact] {
        assert_eq!(marked(vec![bot(false)], false, true, mode), ["Bots"]);
        assert!(marked(vec![bot(false)], false, false, mode).is_empty());
        let row = marked(vec![bot(true)], false, true, mode);
        assert!(row.len() == 1 && row[0] != "Bots", "{row:?}");
    }
    let folded = marked(vec![bot(true)], true, true, SidebarMode::Expanded);
    assert_eq!(folded, ["Bots"]);
}

/// The row on screen is drawn as selected, and says that it is.
#[test]
fn current_rows_say_they_are_selected() {
    let selected = |element: Element<'_, SidebarAction>| -> Vec<String> {
        accessible_buttons(element)
            .iter()
            .filter(|node| node.is_selected() == Some(true))
            .filter_map(|node| node.label().map(str::to_owned))
            .collect()
    };
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let project = &model.projects[0];
    let mut state = expanded_worktree_state();
    assert_eq!(
        selected(project_list(&model, &state, false, false)),
        Vec::<String>::new()
    );
    state.select_checkout_row(SelectionRow::Worktree(project.id, project.worktrees[1].id));
    let rows = selected(project_list(&model, &state, false, false));
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].contains("fix-sidebar"), "{rows:?}");

    let model = panel_model();
    let mut state = panel_state(&model);
    let path = repo_path("README.md");
    state.select_file(&main_key(), Some((path.as_path(), None)));
    assert_eq!(
        selected(files_inspector_panel(&model, &state, false).body),
        ["Open file README.md"]
    );
}

/// The remotes a branch can be published to are one choice.
#[test]
fn remotes_to_publish_to_are_radio_buttons() {
    use iced_accessibility::accesskit::{Role, Toggled};
    let mut model = panel_model();
    let mut snapshot = snapshot();
    snapshot
        .remotes
        .push(panel_remote("fork", "https://github.com/fork/cagents.git"));
    model.source_control = Some(SourceControlModel::ready(main_key(), &snapshot));
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::OpenPublish {
        key: main_key(),
        branch: ValidatedBranchName::parse("main").unwrap(),
        remotes: vec!["origin".into(), "fork".into()],
    });
    let chosen = |state: &SidebarState| -> Vec<Option<Toggled>> {
        accessible_buttons(git_inspector_panel(&model, state, false).body)
            .iter()
            .filter(|node| node.role() == Role::RadioButton)
            .map(|node| node.toggled())
            .collect()
    };
    let (on, off) = (Some(Toggled::True), Some(Toggled::False));
    assert_eq!(chosen(&state), [on, off]);
    state.apply(&SidebarAction::PublishRemoteChanged {
        key: main_key(),
        remote: "fork".into(),
    });
    assert_eq!(chosen(&state), [off, on]);
}

/// The accessible names an element publishes, in tree order.
fn accessible_names(
    renderer: &cosmic::Renderer,
    element: Element<'_, SidebarAction>,
) -> Vec<String> {
    accessible_descriptions(renderer, element)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// Each accessible name an element publishes with its description, empty
/// when it has none, in tree order.
fn accessible_descriptions(
    renderer: &cosmic::Renderer,
    mut element: Element<'_, SidebarAction>,
) -> Vec<(String, String)> {
    use cosmic::iced::advanced::mouse;

    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1280.0, 4_000.0)),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| {
            let node = node.node();
            node.label().map(|label| {
                (
                    label.to_owned(),
                    node.description().unwrap_or_default().to_owned(),
                )
            })
        })
        .collect()
}

/// A row's name says what its tooltip shows, so its description holds only
/// what the name leaves out: where a worktree is and what its pull request is
/// called. How to open a row in a new slot is not read out on every one.
#[test]
fn a_rows_description_repeats_nothing_its_name_says() {
    let renderer = headless_renderer();
    let of = |element: Element<'static, SidebarAction>, kind: &str| -> Vec<String> {
        let rows: Vec<String> = accessible_descriptions(&renderer, element)
            .into_iter()
            .filter(|(name, _)| name.starts_with(kind))
            .map(|(_, description)| description)
            .collect();
        assert!(!rows.is_empty(), "a row named {kind:?}");
        rows
    };

    let channel = SidebarChannel::new(
        ChannelId::new(),
        "Webhook retries".into(),
        false,
        None,
        false,
        2,
        true,
        0,
    )
    .with_branch(Some("feat/webhook-retries".into()));
    let row = channel_view(
        &project(),
        &channel,
        Listing::Live,
        channel.attention,
        false,
        false,
        None,
        "",
        ChannelOffers {
            new_slot: true,
            ..Default::default()
        },
    );
    assert_eq!(of(row, "Open channel "), [""]);

    let mut worktree = project().worktrees.remove(1);
    worktree.set_pull_request(project().pull_requests.remove(0));
    let row = worktree_view(
        &project(),
        &worktree,
        false,
        None,
        false,
        GitHubOffer::Ready,
        ProjectMenus::default(),
        WorktreeRowState::default(),
        false,
        None,
        "",
        true,
    );
    assert_eq!(
        of(row, "Open worktree "),
        ["/repo/fix-sidebar\nPull request #42: Polish sidebar"]
    );
    // A row with no branch is named by its path.
    let detached = SidebarWorktree::from_durable(
        WorktreeId::from_uuid(Uuid::from_u128(4)),
        "/repo/loose".into(),
        None,
    );
    assert!(detached.chrome.accessible_name.contains("/repo/loose"));
    assert!(detached.chrome.description.is_empty());

    // Panes, in the list and under In progress.
    let (model, mut state, _) = hidden_checkouts_scene();
    let panes = of(project_list(&model, &state, false, false), "Open pane ");
    assert!(panes.iter().all(String::is_empty), "{panes:?}");
    state.unfold_in_progress();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    let panes = of(project_list(&model, &state, false, false), "Open pane ");
    assert!(panes.iter().all(String::is_empty), "{panes:?}");
}

/// Every bound in a layout, in tree order, to compare two layouts whole.
fn layout_bounds(node: &layout::Node, origin: cosmic::iced::Vector, out: &mut Vec<Rectangle>) {
    let bounds = node.bounds() + origin;
    out.push(bounds);
    for child in node.children() {
        layout_bounds(child, cosmic::iced::Vector::new(bounds.x, bounds.y), out);
    }
}

/// A kept list layout must be the layout the list would compute afresh.
/// Hovering or focusing a project header narrows its name for its commands,
/// so the list is driven through pointer moves over every row, and keyboard
/// focus onto the header, beside an uncached copy fed the same events. A
/// channel's or worktree's delete button covers its row's end instead, so
/// hovering those rows lays nothing out again.
#[test]
fn cached_project_list_layout_matches_a_fresh_layout_through_hover_and_focus() {
    use cosmic::iced::{
        Event, Point, Vector,
        advanced::{Shell, clipboard, mouse, widget::operation},
        time::Instant,
        window,
    };
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let state = expanded_worktree_state();
    let mut cached = crate::retained_subtree::view_pure(
        SidebarProjectsProps::capture(&model, &state, false, false),
        build_project_list,
    );
    let mut fresh = project_list(&model, &state, false, false);
    let mut cached_tree = Tree::new(&cached);
    let mut fresh_tree = Tree::new(&fresh);
    let viewport = Rectangle::with_size(Size::new(280.0, 640.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let bounds = |node: &layout::Node| {
        let mut out = Vec::new();
        layout_bounds(node, Vector::ZERO, &mut out);
        out
    };
    let mut cached_node = cached
        .as_widget_mut()
        .layout(&mut cached_tree, &renderer, &limits);
    let mut fresh_node = fresh
        .as_widget_mut()
        .layout(&mut fresh_tree, &renderer, &limits);
    assert_eq!(
        bounds(crate::retained_subtree::content_layout(&cached_tree)),
        bounds(&fresh_node)
    );
    let rows: Vec<Point> = {
        let nodes = cached.as_widget().a11y_nodes(
            Layout::new(&cached_node),
            &cached_tree,
            mouse::Cursor::Unavailable,
        );
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| node.node().bounds())
            .map(|rect| Point::new((rect.x1 - 4.0) as f32, ((rect.y0 + rect.y1) / 2.0) as f32))
            .collect()
    };
    // And the project header's name, where its commands show on hover.
    struct ControlBounds {
        target: Id,
        bounds: Option<Rectangle>,
    }
    impl operation::Operation for ControlBounds {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn operation::Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            if id == Some(&self.target) {
                self.bounds = Some(bounds);
            }
        }
    }
    // A list's headers are laid out apart from its rows, so the header's
    // name is found by its id rather than among the list's bounds.
    let header_id = model.projects[0].chrome.open_id.clone();
    fn control_bounds(
        element: &mut Element<'_, SidebarAction>,
        tree: &mut Tree,
        node: &layout::Node,
        renderer: &cosmic::Renderer,
        target: &Id,
    ) -> Rectangle {
        let mut control = ControlBounds {
            target: target.clone(),
            bounds: None,
        };
        element
            .as_widget_mut()
            .operate(tree, Layout::new(node), renderer, &mut control);
        control.bounds.expect("the project header is mounted")
    }
    let header =
        |element: &mut Element<'_, SidebarAction>, tree: &mut Tree, node: &layout::Node| {
            control_bounds(element, tree, node, &renderer, &header_id)
        };
    let resting = header(&mut fresh, &mut fresh_tree, &fresh_node);
    let rows: Vec<Point> = [resting.center()].into_iter().chain(rows).collect();
    assert!(rows.len() > 4, "the fixture lists several rows");
    let mut relaid = 0;
    let mut messages = Vec::new();
    for (step, at) in rows
        .into_iter()
        .chain([Point::new(-10.0, -10.0)])
        .enumerate()
    {
        let event = Event::Mouse(mouse::Event::CursorMoved { position: at });
        let before = (
            bounds(crate::retained_subtree::content_layout(&cached_tree)),
            header(&mut cached, &mut cached_tree, &cached_node),
        );
        let mut invalid = [false; 2];
        for (index, (element, tree, node)) in [
            (&mut cached, &mut cached_tree, &cached_node),
            (&mut fresh, &mut fresh_tree, &fresh_node),
        ]
        .into_iter()
        .enumerate()
        {
            let mut shell = Shell::new(&mut messages);
            element.as_widget_mut().update(
                tree,
                &event,
                Layout::new(node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut shell,
                &viewport,
            );
            invalid[index] = shell.is_layout_invalid();
        }
        assert_eq!(
            invalid[0], invalid[1],
            "step {step} reports the same relayout"
        );
        cached_node = cached
            .as_widget_mut()
            .layout(&mut cached_tree, &renderer, &limits);
        fresh_node = fresh
            .as_widget_mut()
            .layout(&mut fresh_tree, &renderer, &limits);
        let after = (
            bounds(crate::retained_subtree::content_layout(&cached_tree)),
            header(&mut cached, &mut cached_tree, &cached_node),
        );
        assert_eq!(
            after,
            (
                bounds(&fresh_node),
                header(&mut fresh, &mut fresh_tree, &fresh_node)
            ),
            "step {step}"
        );
        relaid += usize::from(after != before);
    }
    assert!(relaid > 0, "hovering a project header relays the list");

    // Keyboard focus onto a project header reveals its commands too. The
    // window moves focus with an operation, which has no shell, and then
    // redraws: that redraw must ask for the layout that reveals them.
    let focus = selection_row_focus_id(SelectionRow::Project(project_id(1)));
    for (element, tree, node) in [
        (&mut cached, &mut cached_tree, &cached_node),
        (&mut fresh, &mut fresh_tree, &fresh_node),
    ] {
        element.as_widget_mut().operate(
            tree,
            Layout::new(node),
            &renderer,
            &mut operation::focusable::focus::<()>(focus.clone()),
        );
        let mut shell = Shell::new(&mut messages);
        element.as_widget_mut().update(
            tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        assert!(shell.is_layout_invalid(), "the redraw after focus relays");
    }
    cached_node = cached
        .as_widget_mut()
        .layout(&mut cached_tree, &renderer, &limits);
    fresh_node = fresh
        .as_widget_mut()
        .layout(&mut fresh_tree, &renderer, &limits);
    assert_eq!(
        bounds(crate::retained_subtree::content_layout(&cached_tree)),
        bounds(&fresh_node)
    );
    let focused = header(&mut cached, &mut cached_tree, &cached_node);
    assert_eq!(focused, header(&mut fresh, &mut fresh_tree, &fresh_node));
    assert!(
        focused.width < resting.width,
        "focus reveals the header's commands: {resting:?} {focused:?}"
    );
}

/// An unchanged list is neither swept for named states nor laid out
/// again, while a widget before it may still ask the window to relayout.
#[test]
fn unchanged_cached_project_list_skips_the_named_sweep_and_layout() {
    use cosmic::iced::{
        Event, Point,
        advanced::{Shell, clipboard, mouse},
    };
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let state = expanded_worktree_state();
    let make = |modal| {
        crate::retained_subtree::view_pure(
            SidebarProjectsProps::capture(&model, &state, false, modal),
            build_project_list,
        )
    };
    let mut element = make(false);
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(280.0, 640.0));
    let layouts = || crate::retained_subtree::LAYOUTS.with(std::cell::Cell::get);
    let start = layouts();
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        tree.take_all_named().is_empty(),
        "the runtime's sweep does not enter the list"
    );
    for _ in 0..3 {
        element = make(false);
        tree.diff(element.as_widget_mut());
        drop(
            element
                .as_widget_mut()
                .layout(&mut tree, &renderer, &limits),
        );
    }
    assert_eq!(layouts() - start, 1, "an unchanged list keeps its layout");

    // An event the rows ignore leaves a pending window relayout pending.
    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    shell.invalidate_layout();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(-10.0, -10.0),
        }),
        Layout::new(&node),
        mouse::Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut shell,
        &Rectangle::with_size(Size::new(280.0, 640.0)),
    );
    assert!(shell.is_layout_invalid());
    drop(
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits),
    );
    assert_eq!(
        layouts() - start,
        1,
        "another widget's relayout keeps the list's"
    );

    drop(element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(320.0, 640.0)),
    ));
    assert_eq!(layouts() - start, 2, "new limits lay the list out again");
    element = make(true);
    tree.diff(element.as_widget_mut());
    drop(element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(320.0, 640.0)),
    ));
    assert_eq!(layouts() - start, 3, "a rebuilt list is laid out again");
}

/// A row content that notes each update, cursor query and overlay
/// request reaching it, reports focus while `focus` names it, and has a
/// menu open while `menu` does. Laid out 20 pixels tall.
mod row_probe {
    use super::*;
    use cosmic::iced::{
        Event, Length, Vector,
        advanced::{
            Clipboard, Shell, Widget, mouse, overlay, renderer,
            widget::{Operation, operation},
        },
    };
    use cosmic::{Renderer, Theme};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    pub type Log = Rc<RefCell<Vec<usize>>>;

    #[derive(Clone, Default)]
    pub struct Logs {
        pub updates: Log,
        pub queries: Log,
        /// Rows whose controls an operation visited, such as a row finding
        /// its focus.
        pub operations: Log,
        pub overlays: Log,
        pub menu: Rc<Cell<Option<usize>>>,
        pub focus: Rc<Cell<Option<usize>>>,
    }

    impl Logs {
        /// `count` action rows of probes, in a column.
        pub fn rows(&self, count: usize) -> Element<'static, SidebarAction> {
            widget::column::with_children(
                (0..count)
                    .map(|row| {
                        let probe = || {
                            Element::new(Probe {
                                row,
                                logs: self.clone(),
                            })
                        };
                        row_interaction::RowInteraction::actions(probe(), probe(), 0.0)
                    })
                    .collect::<Vec<_>>(),
            )
            .into()
        }

        /// `count` selectable rows of probes, in a column. A probe's focus
        /// is not the row's own target, as a row's delete button isn't.
        pub fn selectable_rows(&self, count: usize) -> Element<'static, SidebarAction> {
            let state = SidebarState::default();
            widget::column::with_children(
                (0..count)
                    .map(|row| {
                        row_interaction::RowInteraction::selectable(
                            Element::new(Probe {
                                row,
                                logs: self.clone(),
                            }),
                            SelectionRow::Channel(ChannelId::new()),
                            &state.nav,
                            true,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .into()
        }

        /// The rows each log names since it was last taken, in order and
        /// without repeats.
        pub fn take(log: &Log) -> Vec<usize> {
            let mut rows = std::mem::take(&mut *log.borrow_mut());
            rows.dedup();
            rows
        }
    }

    struct Probe {
        row: usize,
        logs: Logs,
    }

    struct Menu;

    impl overlay::Overlay<SidebarAction, Theme, Renderer> for Menu {
        fn layout(&mut self, _: &Renderer, bounds: Size) -> layout::Node {
            layout::Node::new(bounds)
        }
        fn draw(
            &self,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
        ) {
        }
    }

    struct Focus(bool);

    impl operation::Focusable for Focus {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {}
        fn unfocus(&mut self) {}
    }

    impl Widget<SidebarAction, Theme, Renderer> for Probe {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fixed(20.0))
        }
        fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
            layout::Node::new(limits.resolve(Length::Fill, Length::Fixed(20.0), Size::ZERO))
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
        fn operate(
            &mut self,
            _: &mut Tree,
            layout: Layout<'_>,
            _: &Renderer,
            operation: &mut dyn Operation,
        ) {
            self.logs.operations.borrow_mut().push(self.row);
            operation.focusable(
                None,
                layout.bounds(),
                &mut Focus(self.logs.focus.get() == Some(self.row)),
            );
        }
        fn update(
            &mut self,
            _: &mut Tree,
            _: &Event,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Renderer,
            _: &mut dyn Clipboard,
            _: &mut Shell<'_, SidebarAction>,
            _: &Rectangle,
        ) {
            self.logs.updates.borrow_mut().push(self.row);
        }
        fn mouse_interaction(
            &self,
            _: &Tree,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
            _: &Renderer,
        ) -> mouse::Interaction {
            self.logs.queries.borrow_mut().push(self.row);
            mouse::Interaction::None
        }
        fn overlay<'a>(
            &'a mut self,
            _: &'a mut Tree,
            _: Layout<'a>,
            _: &Renderer,
            _: &Rectangle,
            _: Vector,
        ) -> Option<overlay::Element<'a, SidebarAction, Theme, Renderer>> {
            self.logs.overlays.borrow_mut().push(self.row);
            (self.logs.menu.get() == Some(self.row)).then(|| overlay::Element::new(Box::new(Menu)))
        }
    }
}

/// Visits every widget, as the runtime's focus operations do.
struct VisitAll;

impl cosmic::iced::advanced::widget::Operation for VisitAll {
    fn traverse(
        &mut self,
        operate: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
    ) {
        operate(self);
    }
}

/// Every frame and every message sends each widget in the window a
/// redraw or resize request, so a long list must not walk the rows it has
/// scrolled away. Input that can concern any row, such as keys for a
/// focused one, still reaches them all; a row that was hovered hears the
/// redraw that tells it the pointer has gone; and a focused row keeps
/// every frame.
#[test]
fn rows_out_of_view_let_frame_broadcasts_pass() {
    #[cfg(target_os = "linux")]
    use cosmic::iced::event::{PlatformSpecific, wayland};
    use cosmic::iced::{
        Event, Point, Vector,
        advanced::{Shell, clipboard, mouse},
        keyboard,
        time::Instant,
        window,
    };
    use row_probe::Logs;

    let logs = Logs::default();
    let mut list = logs.rows(100);
    let renderer = headless_renderer();
    let mut tree = Tree::new(&list);
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(280.0, 2000.0)),
    );
    let list = &mut list;
    let tree = &mut tree;
    // Rows 0 to 9 fill the first 200 pixels; rows 50 to 59 the view
    // scrolled to 1000.
    let top = Rectangle::new(Point::ORIGIN, Size::new(280.0, 200.0));
    let scrolled = Rectangle::new(Point::new(0.0, 1000.0), Size::new(280.0, 200.0));
    let send = |list: &mut Element<'_, SidebarAction>,
                tree: &mut Tree,
                event: Event,
                cursor: mouse::Cursor,
                viewport: &Rectangle| {
        let mut messages = Vec::new();
        list.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            cursor,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            viewport,
        );
        Logs::take(&logs.updates)
    };
    // Overlays take the window's viewport, and the scroll as translation.
    let screen = Rectangle::new(Point::ORIGIN, Size::new(280.0, 200.0));
    let collect = |list: &mut Element<'_, SidebarAction>, tree: &mut Tree, scroll: f32| {
        let open = list
            .as_widget_mut()
            .overlay(
                tree,
                Layout::new(&node),
                &renderer,
                &screen,
                Vector::new(0.0, -scroll),
            )
            .is_some();
        (Logs::take(&logs.overlays), open)
    };
    let focus_on = |list: &mut Element<'_, SidebarAction>, tree: &mut Tree, row| {
        logs.focus.set(row);
        list.as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut VisitAll);
    };
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let away = mouse::Cursor::Unavailable;
    let rows = |rows: &[std::ops::Range<usize>], extra: &[usize]| {
        rows.iter()
            .cloned()
            .flatten()
            .chain(extra.iter().copied())
            .collect::<Vec<_>>()
    };

    assert_eq!(send(list, tree, redraw(), away, &top), rows(&[0..10], &[]));
    // Only Wayland sends a resize request to every widget.
    #[cfg(target_os = "linux")]
    assert_eq!(
        send(
            list,
            tree,
            Event::PlatformSpecific(PlatformSpecific::Wayland(wayland::Event::RequestResize)),
            away,
            &scrolled,
        ),
        rows(&[50..60], &[])
    );
    assert_eq!(
        send(
            list,
            tree,
            Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::SHIFT
            )),
            away,
            &scrolled,
        ),
        rows(&[0..100], &[]),
        "keys reach rows out of view"
    );
    let over_first = mouse::Cursor::Available(Point::new(10.0, 10.0));
    assert_eq!(
        send(
            list,
            tree,
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(10.0, 10.0)
            }),
            over_first,
            &top,
        ),
        rows(&[0..10], &[])
    );
    // Row 0 was hovered when the list scrolled away from it.
    assert_eq!(
        send(list, tree, redraw(), away, &scrolled),
        rows(&[0..1, 50..60], &[]),
        "the hovered row hears that the pointer has gone"
    );
    assert_eq!(
        send(list, tree, redraw(), away, &scrolled),
        rows(&[50..60], &[])
    );

    // Focus moved by an operation, as keyboard navigation does, to a row
    // out of view.
    focus_on(list, tree, Some(80));
    assert_eq!(
        send(list, tree, redraw(), away, &scrolled),
        rows(&[50..60], &[80]),
        "a focused row out of view keeps its frames"
    );
    let _ = Logs::take(&logs.operations);
    assert_eq!(
        send(
            list,
            tree,
            Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0.0, y: -1.0 },
            }),
            away,
            &scrolled,
        ),
        rows(&[50..60], &[80]),
        "wheel input reaches visible and focused rows"
    );
    assert!(
        Logs::take(&logs.operations).is_empty(),
        "wheel input uses the established focus"
    );
    focus_on(list, tree, None);
    assert_eq!(
        send(list, tree, redraw(), away, &scrolled),
        rows(&[50..60], &[]),
        "once focus leaves, so do the frames"
    );

    let over_scrolled = mouse::Cursor::Available(Point::new(10.0, 1010.0));
    // The row the pointer moved over asked whether it was on an action.
    drop(Logs::take(&logs.queries));
    let _ = list.as_widget().mouse_interaction(
        tree,
        Layout::new(&node),
        over_scrolled,
        &scrolled,
        &renderer,
    );
    assert_eq!(
        Logs::take(&logs.queries),
        rows(&[50..60], &[]),
        "only rows in view are asked for the cursor"
    );

    assert_eq!(collect(list, tree, 1000.0), (rows(&[50..60], &[]), false));
    logs.menu.set(Some(55));
    assert_eq!(collect(list, tree, 1000.0), (rows(&[50..60], &[]), true));
    assert_eq!(
        collect(list, tree, 0.0),
        (rows(&[0..10], &[55]), true),
        "a menu still open as its row leaves the view stays open"
    );
    assert_eq!(
        send(list, tree, redraw(), away, &top),
        rows(&[0..10], &[55]),
        "a row whose overlay is on screen keeps its frames, so a tooltip \
             fading out as its row scrolls away can finish"
    );
    logs.menu.set(None);
    assert_eq!(collect(list, tree, 0.0), (rows(&[0..10], &[55]), false));
    assert_eq!(
        collect(list, tree, 0.0),
        (rows(&[0..10], &[]), false),
        "once closed, the row is left alone"
    );
    assert_eq!(
        send(list, tree, redraw(), away, &top),
        rows(&[0..10], &[]),
        "and its frames stop"
    );
}

/// A control focused inside a row, such as its delete button, keeps the
/// row's frames out of view even though the row's own target isn't
/// focused.
#[test]
fn rows_out_of_view_keep_frames_for_a_control_focused_within() {
    use cosmic::iced::{
        Event, Point,
        advanced::{Shell, clipboard, mouse},
        time::Instant,
        window,
    };
    use row_probe::Logs;

    let logs = Logs::default();
    let mut list = logs.selectable_rows(30);
    let renderer = headless_renderer();
    let mut tree = Tree::new(&list);
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(280.0, 600.0)),
    );
    let top = Rectangle::new(Point::ORIGIN, Size::new(280.0, 200.0));
    let redraw = |list: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let mut messages = Vec::new();
        list.as_widget_mut().update(
            tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &top,
        );
        Logs::take(&logs.updates)
    };
    assert_eq!(redraw(&mut list, &mut tree), (0..10).collect::<Vec<_>>());
    logs.focus.set(Some(20));
    list.as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut VisitAll);
    assert_eq!(
        redraw(&mut list, &mut tree),
        (0..10).chain([20]).collect::<Vec<_>>()
    );
    logs.focus.set(None);
    list.as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut VisitAll);
    assert_eq!(
        redraw(&mut list, &mut tree),
        (0..10).collect::<Vec<_>>(),
        "once focus leaves the row, so do its frames"
    );
}

/// Finding a row's focus walks its controls. Frames and pointer motion move
/// no focus, so a row looks again only after an event that may have moved
/// it, or once it is rebuilt; an operation that moves focus tells the row
/// itself.
#[test]
fn rows_find_focus_only_when_it_may_have_moved() {
    use cosmic::iced::{
        Event, Point,
        advanced::{Shell, clipboard, mouse},
        keyboard,
        time::Instant,
        window,
    };
    use row_probe::Logs;

    let logs = Logs::default();
    let mut list = logs.selectable_rows(30);
    let renderer = headless_renderer();
    let mut tree = Tree::new(&list);
    let limits = layout::Limits::new(Size::ZERO, Size::new(280.0, 600.0));
    let node = list.as_widget_mut().layout(&mut tree, &renderer, &limits);
    let top = Rectangle::new(Point::ORIGIN, Size::new(280.0, 200.0));
    // Each row a row walked to find its focus, once per walk.
    let send = |list: &mut Element<'_, SidebarAction>, tree: &mut Tree, event: Event| {
        let mut messages = Vec::new();
        list.as_widget_mut().update(
            tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(10.0, 10.0)),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &top,
        );
        Logs::take(&logs.updates);
        std::mem::take(&mut *logs.operations.borrow_mut())
    };
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let in_view = (0..10).collect::<Vec<_>>();
    let none = Vec::<usize>::new();

    assert_eq!(
        send(&mut list, &mut tree, redraw()),
        in_view,
        "a new row looks once"
    );
    assert_eq!(send(&mut list, &mut tree, redraw()), none);
    assert_eq!(
        send(
            &mut list,
            &mut tree,
            Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(10.0, 10.0)
            }),
        ),
        none
    );

    // An operation moving focus, as keyboard navigation does, finds it.
    logs.focus.set(Some(20));
    list.as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut VisitAll);
    Logs::take(&logs.operations);
    assert_eq!(send(&mut list, &mut tree, redraw()), none);

    assert_eq!(
        send(
            &mut list,
            &mut tree,
            Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::SHIFT
            )),
        ),
        (0..30).flat_map(|row| [row, row]).collect::<Vec<_>>(),
        "a key may move focus in any row, before or while the row handles it"
    );
    assert_eq!(send(&mut list, &mut tree, redraw()), none);

    // Laying a row out again, as hovering its actions does, may move its
    // target within it.
    let _ = list.as_widget_mut().layout(&mut tree, &renderer, &limits);
    assert_eq!(
        send(&mut list, &mut tree, redraw()),
        (0..10).chain([20]).collect::<Vec<_>>(),
        "a row laid out again looks again"
    );
    assert_eq!(send(&mut list, &mut tree, redraw()), none);

    let mut rebuilt = logs.selectable_rows(30);
    tree.diff(&mut rebuilt);
    assert_eq!(
        send(&mut rebuilt, &mut tree, redraw()),
        (0..10).chain([20]).collect::<Vec<_>>(),
        "a rebuilt row looks again; the focused one out of view keeps its frames"
    );
}

/// A selected row's fill is drawn where its target is now, though the row
/// moved since it last looked for it, as a pinned header does while the list
/// scrolls under it.
#[test]
fn a_selected_rows_fill_follows_the_row() {
    use cosmic::iced::{
        Color, Event, Vector,
        advanced::{Shell, clipboard, mouse, renderer::Headless as _, renderer::Style},
        time::Instant,
        window,
    };

    let row = SelectionRow::Channel(ChannelId::new());
    let mut state = SidebarState::default();
    state.select_rows(row, SelectionIntent::Toggle, &[row]);
    let target = widget::button::custom(widget::Space::new().height(20))
        .width(Length::Fill)
        .id(selection_row_focus_id(row))
        .class(cosmic::theme::Button::Text);
    let mut element = row_interaction::RowInteraction::selectable(
        widget::container(target).padding([0, 0, 0, 40]).into(),
        row,
        &state.nav,
        true,
    );
    let mut renderer = headless_renderer();
    let theme = cosmic::Theme::dark();
    let size = Size::new(200.0, 80.0);
    let viewport = Rectangle::with_size(size);
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(size.width, 20.0)),
    );
    let mut redraw = |layout| {
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            layout,
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    };
    redraw(Layout::new(&node));
    // Pinned below where it was when it looked, without being laid out again.
    let moved = Layout::with_offset(Vector::new(0.0, 50.0), &node);
    redraw(moved);
    element.as_widget().draw(
        &tree,
        &mut renderer,
        &theme,
        &Style::default(),
        moved,
        mouse::Cursor::Unavailable,
        &viewport,
    );

    let pixels = renderer.screenshot(
        Size::new(size.width as u32, size.height as u32),
        1.0,
        Color::BLACK,
    );
    let filled = |x: usize, y: usize| {
        let offset = (y * size.width as usize + x) * 4;
        pixels[offset..offset + 3].iter().any(|value| *value > 0)
    };
    assert!(filled(120, 60), "the fill is under the row's target");
    assert!(!filled(20, 60), "the fill leaves the row's indent");
    assert!(!filled(120, 10), "no fill is left where the row was");
}

/// The same culling through the sidebar's own scrollable, which hands its
/// content a viewport in content coordinates for events and the cursor,
/// and screen coordinates plus its translation for overlays. A test with
/// a bare column only stands in for those.
#[test]
fn rows_out_of_view_of_the_project_scroll_let_frame_broadcasts_pass() {
    use cosmic::iced::{
        Event, Point, Vector,
        advanced::{Shell, clipboard, mouse, widget::operation},
        time::Instant,
        window,
    };
    use row_probe::Logs;

    let logs = Logs::default();
    let mut list = project_scroll(
        logs.rows(100),
        SidebarFilter::All,
        row_interaction::StickyViewport::default(),
    );
    let renderer = headless_renderer();
    let mut tree = Tree::new(&list);
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(280.0, 200.0)),
    );
    let screen = Rectangle::new(Point::ORIGIN, Size::new(280.0, 200.0));
    let redraw = |list: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let mut messages = Vec::new();
        list.as_widget_mut().update(
            tree,
            &Event::Window(window::Event::RedrawRequested(Instant::now())),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &screen,
        );
        Logs::take(&logs.updates)
    };
    assert_eq!(redraw(&mut list, &mut tree), (0..10).collect::<Vec<_>>());

    list.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::scrollable::scroll_to::<()>(
            stable_id("projects.scroll"),
            operation::scrollable::AbsoluteOffset {
                x: None,
                y: Some(1000.0),
            },
        ),
    );
    drop(Logs::take(&logs.updates));
    assert_eq!(
        redraw(&mut list, &mut tree),
        (50..60).collect::<Vec<_>>(),
        "scrolled, the rows in view are those the scroll shows"
    );

    let _ = list.as_widget().mouse_interaction(
        &tree,
        Layout::new(&node),
        mouse::Cursor::Available(Point::new(10.0, 10.0)),
        &screen,
        &renderer,
    );
    assert_eq!(
        Logs::take(&logs.queries),
        (50..60).collect::<Vec<_>>(),
        "only rows in view are asked for the cursor"
    );

    logs.menu.set(Some(52));
    let open = list
        .as_widget_mut()
        .overlay(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &screen,
            Vector::ZERO,
        )
        .is_some();
    assert_eq!(
        (Logs::take(&logs.overlays), open),
        ((50..60).collect::<Vec<_>>(), true),
        "overlays are collected from the rows the scroll shows"
    );
}

/// A row's overlay, such as its menu, handles events apart from the list's
/// own update. When it asks for a new layout, the list lays its rows out
/// again too, and still reports the request to the window.
#[test]
fn cached_project_list_relays_when_a_row_overlay_asks() {
    use cosmic::iced::{
        Event, Length, Point, Vector,
        advanced::{Clipboard, Shell, Widget, clipboard, mouse, overlay, renderer},
    };
    use cosmic::{Renderer, Theme};

    /// A row whose overlay asks for a new layout on every event.
    struct Row;
    struct Menu;
    impl Widget<SidebarAction, Theme, Renderer> for Row {
        fn size(&self) -> Size<Length> {
            Size::new(Length::Fill, Length::Fixed(20.0))
        }
        fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
            layout::Node::new(limits.resolve(Length::Fill, Length::Fixed(20.0), Size::ZERO))
        }
        fn draw(
            &self,
            _: &Tree,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Rectangle,
        ) {
        }
        fn overlay<'a>(
            &'a mut self,
            _: &'a mut Tree,
            _: Layout<'a>,
            _: &Renderer,
            _: &Rectangle,
            _: Vector,
        ) -> Option<overlay::Element<'a, SidebarAction, Theme, Renderer>> {
            Some(overlay::Element::new(Box::new(Menu)))
        }
    }
    impl overlay::Overlay<SidebarAction, Theme, Renderer> for Menu {
        fn layout(&mut self, _: &Renderer, bounds: Size) -> layout::Node {
            layout::Node::new(bounds)
        }
        fn draw(
            &self,
            _: &mut Renderer,
            _: &Theme,
            _: &renderer::Style,
            _: Layout<'_>,
            _: mouse::Cursor,
        ) {
        }
        fn update(
            &mut self,
            _: &Event,
            _: Layout<'_>,
            _: mouse::Cursor,
            _: &Renderer,
            _: &mut dyn Clipboard,
            shell: &mut Shell<'_, SidebarAction>,
        ) {
            shell.invalidate_layout();
        }
    }

    let renderer = headless_renderer();
    let viewport = Rectangle::with_size(Size::new(280.0, 640.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut element = crate::retained_subtree::view((1u64, false, false), || Element::new(Row));
    let mut tree = Tree::new(&element);
    let layouts = || crate::retained_subtree::LAYOUTS.with(std::cell::Cell::get);
    let start = layouts();
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    drop(
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits),
    );
    assert_eq!(layouts() - start, 1);

    let mut messages = Vec::new();
    let mut shell = Shell::new(&mut messages);
    {
        let mut menu = element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO,
            )
            .expect("the row's overlay is forwarded");
        let menu_node = menu.as_overlay_mut().layout(&renderer, viewport.size());
        menu.as_overlay_mut().update(
            &Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(4.0, 4.0),
            }),
            Layout::new(&menu_node),
            mouse::Cursor::Available(Point::new(4.0, 4.0)),
            &renderer,
            &mut clipboard::Null,
            &mut shell,
        );
    }
    assert!(shell.is_layout_invalid(), "the window lays out again");
    drop(
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits),
    );
    assert_eq!(layouts() - start, 2, "and so does the list");
}

/// A pane drag that is cancelled while it highlights a channel, as when a
/// modal opens, clears the highlight from the cached list's rows too.
#[test]
fn cancelled_channel_drag_clears_highlights_in_the_cached_list() {
    use crate::reorder::channel_gesture_tests::{Highlighted, cancelling, highlight};
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let state = expanded_worktree_state();
    let make = || {
        crate::retained_subtree::view_pure(
            SidebarProjectsProps::capture(&model, &state, false, false),
            build_project_list,
        )
    };
    let mut element = make();
    let mut tree = Tree::new(&element);
    let limits = layout::Limits::new(Size::ZERO, Size::new(280.0, 640.0));
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let highlighted = |element: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let mut count = Highlighted::default();
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), &renderer, &mut count);
        count.0
    };
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut highlight(ChannelId::from_uuid(Uuid::from_u128(91))),
    );
    assert_eq!(highlighted(&mut element, &mut tree), 1);
    element = make();
    tree.diff(element.as_widget_mut());
    assert_eq!(
        highlighted(&mut element, &mut tree),
        1,
        "an ordinary frame keeps the highlight"
    );
    element = make();
    cancelling(|| tree.diff(element.as_widget_mut()));
    assert_eq!(highlighted(&mut element, &mut tree), 0);
}

/// Try again goes once the project has been read. Its heading, which is what
/// the project is opened and folded by, has the keyboard then.
#[test]
fn a_project_read_again_takes_the_keyboard_from_try_again_to_its_heading() {
    use cosmic::iced::advanced::widget::operation::{self, Operation as _};
    let renderer = headless_renderer();
    let state = expanded_worktree_state();
    let mut unread = display_project();
    unread.unreachable = Some("No folder found at /repo/cagents".into());
    let retry = unread.chrome.retry_id.clone();
    let heading = selection_row_focus_id(SelectionRow::Project(unread.id));
    let before = SidebarModel::ready(SidebarMode::Expanded, vec![unread]);
    let after = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let list = |model: &SidebarModel| {
        crate::retained_subtree::view_pure(
            SidebarProjectsProps::capture(model, &state, false, false),
            build_project_list,
        )
    };
    let limits = layout::Limits::new(Size::ZERO, Size::new(280.0, 900.0));
    let mut element = list(&before);
    let mut tree = Tree::new(&element);
    let focused = |element: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let node = element.as_widget_mut().layout(tree, &renderer, &limits);
        let mut probe = operation::focusable::find_focused();
        element.as_widget_mut().operate(
            tree,
            Layout::new(&node),
            &renderer,
            &mut operation::black_box(&mut probe),
        );
        match probe.finish() {
            operation::Outcome::Some(id) => Some(id),
            _ => None,
        }
    };
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(retry.clone()),
    );
    assert_eq!(focused(&mut element, &mut tree), Some(retry));

    let mut element = list(&after);
    tree.diff(element.as_widget_mut());
    assert_eq!(focused(&mut element, &mut tree), Some(heading));
}

/// The list reconciles its own named states when it is rebuilt, so a
/// focused row stays focused when it moves, as it does when a project
/// before it is added.
#[test]
fn rebuilt_cached_project_list_keeps_a_moved_row_focused() {
    use cosmic::iced::advanced::widget::operation;
    #[derive(Default)]
    struct Focused(Option<Id>);
    impl operation::Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn operation::Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }
    let renderer = headless_renderer();
    let state = expanded_worktree_state();
    let mut other = project();
    other.id = project_id(7);
    other.name = "Another".into();
    other.repository = "/repo/another".into();
    for worktree in &mut other.worktrees {
        worktree.id = WorktreeId::new();
        worktree.path = PathBuf::from("/repo/another").join(worktree.path.file_name().unwrap());
    }
    other.channels.clear();
    other.pull_requests.clear();
    let before = SidebarModel::ready(SidebarMode::Expanded, vec![display_project()]);
    let after = SidebarModel::ready(SidebarMode::Expanded, vec![other, display_project()]);
    let limits = layout::Limits::new(Size::ZERO, Size::new(280.0, 900.0));
    let mut element = crate::retained_subtree::view_pure(
        SidebarProjectsProps::capture(&before, &state, false, false),
        build_project_list,
    );
    let mut tree = Tree::new(&element);
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let focus = selection_row_focus_id(SelectionRow::Channel(ChannelId::from_uuid(
        Uuid::from_u128(91),
    )));
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(focus.clone()),
    );
    let mut element = crate::retained_subtree::view_pure(
        SidebarProjectsProps::capture(&after, &state, false, false),
        build_project_list,
    );
    tree.diff(element.as_widget_mut());
    let node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut focused = Focused::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut focused);
    assert_eq!(focused.0, Some(focus));
}

#[test]
fn cached_project_list_preserves_actual_accessibility_press_focus_and_overlay_state() {
    use cosmic::iced::{
        Event, Point, Rectangle, Vector,
        advanced::{Shell, clipboard, mouse, widget::operation},
    };
    use std::cell::Cell;
    #[derive(Default)]
    struct Focus(Option<Id>);
    impl operation::Operation for Focus {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn operation::Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }
    /// Whether an operation, which is how native focus, scrolling and
    /// accessibility find a widget, reaches the given focusable ID.
    struct Reaches(Id, bool);
    impl operation::Operation for Reaches {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn operation::Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            _state: &mut dyn operation::Focusable,
        ) {
            self.1 |= id == Some(&self.0);
        }
    }
    let renderer = headless_renderer();
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    // Nothing is under this folder's heading, so pressing it opens the folder.
    let state = SidebarState::default();
    let expected = project_heading_action(&folder, &state).unwrap();
    let id = folder.chrome.open_id.clone();
    let name = format!("Project {}", folder.name);
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![folder]);
    thread_local! {
        static BUILDS: Cell<usize> = const { Cell::new(0) };
    }
    fn counting_build(props: &SidebarProjectsProps) -> Element<'static, SidebarAction> {
        BUILDS.with(|builds| builds.set(builds.get() + 1));
        build_project_list(props)
    }
    let start_builds = BUILDS.with(Cell::get);
    let builds = || BUILDS.with(Cell::get) - start_builds;
    let make = |modal| {
        crate::retained_subtree::view_pure(
            SidebarProjectsProps::capture(&model, &state, false, modal),
            counting_build,
        )
    };
    let mut element = make(false);
    assert_eq!(
        element.as_widget().size(),
        Size::new(Length::Fill, Length::Fill)
    );
    assert_eq!(element.as_widget().size_hint(), element.as_widget().size());
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(280.0, 640.0));
    let limits = layout::Limits::new(Size::ZERO, viewport.size());
    let mut node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(builds(), 1);
    let mut reaches = Reaches(id.clone(), false);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut reaches);
    assert!(
        reaches.1,
        "native ID traversal reaches the actual cached child"
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let target = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .find(|n| n.node().label() == Some(name.as_str()))
        .unwrap();
    let ax_id = target.id().clone();
    let rect = target.node().bounds().unwrap();
    assert!(rect.x1 > rect.x0 && rect.y1 > rect.y0);
    let at = Point::new(
        ((rect.x0 + rect.x1) / 2.0) as f32,
        ((rect.y0 + rect.y1) / 2.0) as f32,
    );
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(id.clone()),
    );
    let mut focus = Focus::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
    assert_eq!(focus.0, Some(id.clone()));
    // Check keyboard focus across a cache hit before sending pointer input.
    // The native button intentionally clears keyboard focus on mouse press.
    element = make(false);
    tree.diff(element.as_widget_mut());
    node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let mut focus = Focus::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
    assert_eq!(
        focus.0,
        Some(id.clone()),
        "keyboard focus survives a cache hit before pointer input"
    );
    assert_eq!(builds(), 1);
    let mut messages = Vec::new();
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Layout::new(&node),
        mouse::Cursor::Available(at),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    // The original native button still owns the complete click after a
    // cache hit. Pressing alone leaves selection alone.
    assert!(messages.is_empty());
    let mut after_press_focus = Focus::default();
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut after_press_focus,
    );
    assert_eq!(
        after_press_focus.0, None,
        "the pinned native button clears keyboard focus on pointer press"
    );
    element = make(false);
    tree.diff(element.as_widget_mut());
    node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let retained = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .find(|n| n.node().label() == Some(name.as_str()))
        .unwrap();
    assert_eq!(retained.id(), &ax_id);
    let mut reaches = Reaches(id.clone(), false);
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut reaches);
    assert!(reaches.1);
    let mut focus = Focus::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut focus);
    assert_eq!(
        focus.0, after_press_focus.0,
        "the post-press native focus survives the cache hit"
    );
    assert_eq!(
        builds(),
        1,
        "unchanged views, layout and AX must not rebuild rows"
    );
    assert_eq!(
        element.as_widget().mouse_interaction(
            &tree,
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &viewport,
            &renderer
        ),
        mouse::Interaction::Grab,
        "the cached project header keeps its existing reorder gesture"
    );
    element.as_widget_mut().update(
        &mut tree,
        &Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        Layout::new(&node),
        mouse::Cursor::Available(at),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert_eq!(messages, vec![expected]);

    // The menu belongs to the same real child Tree, not an AX-only twin.
    messages.clear();
    for event in [
        mouse::Event::ButtonPressed(mouse::Button::Right),
        mouse::Event::ButtonReleased(mouse::Button::Right),
    ] {
        element.as_widget_mut().update(
            &mut tree,
            &Event::Mouse(event),
            Layout::new(&node),
            mouse::Cursor::Available(at),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    assert!(
        element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO
            )
            .is_some()
    );
    element = make(false);
    tree.diff(element.as_widget_mut());
    node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert!(
        element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO
            )
            .is_some()
    );
    assert_eq!(
        builds(),
        1,
        "the cached open menu survives an unrelated view rebuild"
    );
    element = make(true);
    tree.diff(element.as_widget_mut());
    node = element
        .as_widget_mut()
        .layout(&mut tree, &renderer, &limits);
    assert_eq!(builds(), 2, "a changed dependency rebuilds exactly once");
    assert!(
        element
            .as_widget_mut()
            .overlay(
                &mut tree,
                Layout::new(&node),
                &renderer,
                &viewport,
                Vector::ZERO
            )
            .is_none()
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    assert!(
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .any(|n| n.node().label() == Some(name.as_str()) && n.node().is_disabled())
    );
}

/// A Folder project's header is its root, so the Attention list has no
/// checkout row to put the root's panes under: each gets a row of its own,
/// named without a checkout, beside the channels. The header no longer
/// repeats them while expanded, and only aggregates them when collapsed.
#[test]
fn folder_root_panes_list_as_pane_rows_in_attention() {
    use crate::agent::{Activity, ActivityState, Provider};
    use cosmic::iced::{Point, advanced::mouse};
    let mut sidebar = Sidebar::roomy();
    sidebar.state.unfold_in_progress();
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let root = compact_attention_terminal(CardId::new());
    let child = compact_attention_terminal(CardId::new());
    let channel = crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: folder.id,
        title: "Waiting child".into(),
        ordinal: 1,
        shared: true,
        cards: vec![child.id],
        focused: None,
        checkout: None,
    };
    let channel_row = |state, unread| {
        SidebarChannel::new(
            channel.id,
            channel.title.clone(),
            false,
            Some(state),
            unread,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(Some(state), unread, None))
    };
    folder
        .channels
        .push(channel_row(ActivityState::Waiting, true));
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![root.clone(), child.clone()].into(),
        channels: vec![channel.clone()],
        card_scopes: std::collections::HashMap::from([(root.id, folder.repository.clone())]).into(),
        ..Default::default()
    });
    *sidebar.model.projects = vec![folder.clone()];
    sidebar
        .state
        .apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    for (card, state) in [
        (root.id, ActivityState::Idle),
        (child.id, ActivityState::Waiting),
    ] {
        sidebar.state.observe_card_update(card);
        sidebar
            .state
            .set_card_activity(card, Activity::new(Provider::Omp, state));
    }
    end_without_outcome(&mut sidebar.state, root.id);
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    let listed = visible_selection_rows(&sidebar.model, &sidebar.state, false);
    assert_eq!(
        listed,
        vec![
            SelectionRow::Project(folder.id),
            SelectionRow::Channel(channel.id),
            SelectionRow::Card(root.id),
        ]
    );
    let plain = format!("Project {}", folder.name);
    let pane = unknown_outcome_name("Open pane Agent");
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter().any(|(name, _)| name == &plain),
        "the expanded header leaves the root's news to its pane row: {rows:?}"
    );
    let bounds = rows.iter().find(|(name, _)| *name == pane).unwrap().1;
    assert!(
        sidebar
            .click(
                mouse::Button::Left,
                Point::new(
                    ((bounds[0] + bounds[2]) / 2.0) as f32,
                    ((bounds[1] + bounds[3]) / 2.0) as f32,
                )
            )
            .iter()
            .any(
                |action| matches!(action, SidebarAction::ActivateRow(activation)
                if activation.row() == SelectionRow::Card(root.id))
            )
    );

    // Reading the root pane dims its own row only, which keeps its place
    // when its agent goes back to work.
    read(&mut sidebar.state, &sidebar.model, root.id, Vec::new());
    sidebar.state.set_card_activity(
        root.id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    assert_eq!(
        sidebar.state.nav.retained_attention,
        BTreeMap::from([(SelectionRow::Card(root.id), Listing::Read)])
    );
    assert_eq!(
        visible_selection_rows(&sidebar.model, &sidebar.state, false),
        listed
    );
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter()
            .any(|(name, _)| name == "Open pane Agent, 1 agent working, read")
    );
    assert!(rows.iter().any(|(name, _)| name == "Hide handled"));
    sidebar
        .state
        .apply(&SidebarAction::ToggleProject(folder.id));
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter().any(|(name, _)| name
            == &format!("{plain}, 1 channel, 1 agent waiting for your input, 1 unread chat")),
        "the collapsed header aggregates the child's outstanding wait: {rows:?}"
    );
    assert!(
        !rows
            .iter()
            .any(|(name, _)| name.starts_with("Project ") && name.ends_with(", read"))
    );
    let compact = accessible_names(
        &sidebar.renderer,
        body(&sidebar.model, &sidebar.state, true, false),
    );
    assert!(compact.iter().any(|name| name.starts_with(&folder.name)
        && name.contains("1 agent waiting for your input")
        && !name.ends_with(", read")));
    sidebar
        .state
        .apply(&SidebarAction::ToggleProject(folder.id));

    // Hidden, the working root pane moves to Working.
    sidebar.state.apply(&SidebarAction::HideReadAttention);
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    assert_eq!(
        visible_selection_rows(&sidebar.model, &sidebar.state, false),
        vec![
            SelectionRow::Project(folder.id),
            SelectionRow::Channel(channel.id),
            SelectionRow::Card(root.id),
        ],
        "the same pane, now the last row under In progress"
    );
    assert_eq!(
        in_progress_rows(&sidebar.model, &sidebar.state, false)
            .iter()
            .map(|row| row.row())
            .collect::<Vec<_>>(),
        vec![SelectionRow::Card(root.id)]
    );
}

#[test]
fn folder_projection_follows_folder_identity_and_its_kind() {
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let key = folder.folder_key().unwrap();
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![folder.clone()]);
    let terminal = compact_attention_terminal(CardId::new());
    let card = terminal.id;
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![terminal].into(),
        ..Default::default()
    });
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    observe_unknown_outcome(&mut state, card, folder.id, key.worktree_id);
    refresh_attention(&mut state, &mut model, &durable);
    let rebuilt = state.attention_projection_rebuilds;
    state.refresh_attention_projection(&durable, &model.projects);
    assert_eq!(state.attention_projection_rebuilds, rebuilt);
    // A pane row not drawn now is not kept.
    state.acknowledge_agent_update(card, &AttentionPlacement::default());
    assert!(state.nav.retained_attention.is_empty());
    observe_unknown_outcome(&mut state, card, folder.id, key.worktree_id);
    refresh_attention(&mut state, &mut model, &durable);
    read(&mut state, &model, card, Vec::new());
    assert_eq!(
        state.nav.retained_attention,
        BTreeMap::from([(SelectionRow::Card(card), Listing::Read)]),
        "a Folder root keeps its pane's row, never its header"
    );
    assert_eq!(
        model.projects[0].panes[0].checkout(&model.projects[0]),
        None
    );
    refresh_attention(&mut state, &mut model, &durable);
    let at_root = |state: &SidebarState| {
        let projection = state.attention_projection.as_ref().unwrap();
        projection.roots.at(&folder.repository)
    };
    let folder_root = Some(Some((folder.id, key.worktree_id)));
    assert_eq!(at_root(&state), folder_root);
    let clean_rebuilt = state.attention_projection_rebuilds;

    // The same checkout at the same path, but now a real Git worktree whose UUID
    // collides with the Folder synthetic identity: kind must invalidate the cache.
    let mut git = folder.clone().with_kind(ProjectKind::Git);
    let mut root = worktree(999, "main", false);
    root.id = key.worktree_id;
    root.path = folder.repository.clone();
    git.worktrees = vec![root].into();
    *model.projects = vec![git];
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.attention_projection_rebuilds, clean_rebuilt + 1);
    assert_eq!(at_root(&state), folder_root);
    // The pane is the same pane, so its kept row stays; it now names the
    // checkout it runs in.
    state.prune_retained_attention(&model);
    assert_eq!(state.nav.retained_attention.len(), 1);
    assert_eq!(
        model.projects[0].panes[0].checkout(&model.projects[0]),
        Some("main")
    );
    let rebuilt = state.attention_projection_rebuilds;
    *model.projects = vec![folder.clone()];
    refresh_attention(&mut state, &mut model, &durable);
    assert!(state.attention_projection_rebuilds > rebuilt);
    let rebuilt = state.attention_projection_rebuilds;
    model.projects[0].repository = PathBuf::from("/different-folder-root");
    state.refresh_attention_projection(&durable, &model.projects);
    assert_eq!(
        state.attention_projection_rebuilds,
        rebuilt + 1,
        "root inventory changes also invalidate typed projection"
    );
    model.projects.clear();
    state.prune_retained_attention(&model);
    assert!(
        state.nav.retained_attention.is_empty(),
        "removing the Folder removes its kept row"
    );
}

#[test]
fn folder_root_attention_is_rendered_and_filtered_without_a_child_worktree() {
    use crate::agent::{Activity, ActivityState, Provider};
    use cosmic::iced::{Point, advanced::mouse};
    let mut sidebar = Sidebar::roomy();
    sidebar.state.unfold_in_progress();
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let key = folder.folder_key().unwrap();
    let plain = format!("Project {}", folder.name);
    let terminal = compact_attention_terminal(CardId::new());
    let card = terminal.id;
    let durable = Arc::new(crate::model::WorkspaceState {
        card_scopes: std::collections::HashMap::from([(card, folder.repository.clone())]).into(),
        cards: vec![terminal].into(),
        ..Default::default()
    });
    *sidebar.model.projects = vec![folder];
    let (quiet_rows, quiet_image) = sidebar.attention_frame();
    assert_eq!(
        quiet_rows.iter().filter(|(name, _)| name == &plain).count(),
        1
    );
    assert!(
        !quiet_rows
            .iter()
            .any(|(name, _)| name.starts_with("Collapse project "))
    );
    sidebar
        .state
        .observe_agent_update(card, key.project_id, key.worktree_id);
    let (unread_rows, unread_image) = sidebar.attention_frame();
    // The header's name says the count it draws beside its control, which
    // is not read again on its own.
    assert_eq!(
        unread_rows
            .iter()
            .filter(|(name, _)| name == &format!("{plain}, 1 unread chat"))
            .count(),
        1,
        "the rendered Folder root has exactly one unread count: {unread_rows:?}"
    );
    assert!(!unread_rows.iter().any(|(name, _)| name == "1"));
    assert_ne!(
        quiet_image, unread_image,
        "the actual expanded Folder frame must paint its unread indicator"
    );
    sidebar.state.set_agent_activity(
        card,
        key.project_id,
        key.worktree_id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );
    let working = format!("{plain}, 1 agent working, 1 unread chat");
    let (rows, _) = sidebar.attention_frame();
    assert_eq!(rows.iter().filter(|(name, _)| name == &working).count(), 1);
    // Its run ends without saying how, which is for the user to look at.
    sidebar.state.set_agent_activity(
        card,
        key.project_id,
        key.worktree_id,
        Activity::new(Provider::Omp, ActivityState::Idle),
    );
    end_without_outcome(&mut sidebar.state, card);
    sidebar
        .state
        .apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    let (rows, _) = sidebar.attention_frame();
    let pane_name = unknown_outcome_name("Open pane Agent");
    assert!(
        rows.iter().any(|(name, _)| name == &plain)
            && rows.iter().any(|(name, _)| name == &pane_name),
        "the root's news lists the Folder with its pane under it: {rows:?}"
    );
    sidebar
        .state
        .acknowledge_agent_update(card, &AttentionPlacement::default());
    sidebar.state.set_agent_activity(
        card,
        key.project_id,
        key.worktree_id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    let (rows, _) = sidebar.attention_frame();
    assert!(
        !rows.iter().any(|(name, _)| name.starts_with(&plain)),
        "Working alone is not a reason to list the Folder"
    );
    assert!(
        rows.iter()
            .any(|(name, _)| name == "Open pane Agent in Cagents, 1 agent working"),
        "it is in progress instead: {rows:?}"
    );
    sidebar.state.set_agent_activity(
        card,
        key.project_id,
        key.worktree_id,
        Activity::new(Provider::Omp, ActivityState::Waiting),
    );
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter()
            .any(|(name, _)| name == "Open pane Agent, 1 agent waiting for your input")
    );
    let compact_names = accessible_names(
        &sidebar.renderer,
        body(&sidebar.model, &sidebar.state, true, false),
    );
    assert!(
        compact_names
            .iter()
            .any(|name| name.starts_with(&sidebar.model.projects[0].name))
            && compact_names
                .iter()
                .any(|name| name == "Open pane Agent, 1 agent waiting for your input"),
        "the compact rail lists the Folder and its waiting pane: {compact_names:?}"
    );
    sidebar.state.apply(&SidebarAction::ToggleControls);
    sidebar
        .state
        .apply(&SidebarAction::SearchChanged("no-matching-folder".into()));
    let (rows, _) = sidebar.attention_frame();
    assert!(
        !rows.iter().any(|(name, _)| name.starts_with(&plain)),
        "root attention does not bypass search"
    );
    let compact_names = accessible_names(
        &sidebar.renderer,
        body(&sidebar.model, &sidebar.state, true, false),
    );
    assert!(
        !compact_names
            .iter()
            .any(|name| name.starts_with(&sidebar.model.projects[0].name)),
        "an available compact search still filters the Folder root"
    );
    sidebar.state.apply(&SidebarAction::ToggleControls);
    sidebar.state.forget_card_attention(card);
    refresh_attention(&mut sidebar.state, &mut sidebar.model, &durable);
    let (rows, _) = sidebar.attention_frame();
    assert!(!rows.iter().any(|(name, _)| name.starts_with(&plain)));
    let compact_names = accessible_names(
        &sidebar.renderer,
        body(&sidebar.model, &sidebar.state, true, false),
    );
    assert!(
        !compact_names
            .iter()
            .any(|name| name.starts_with(&sidebar.model.projects[0].name)),
        "quiet Folder roots stay out of compact Attention too"
    );
    sidebar
        .state
        .apply(&SidebarAction::SetFilter(SidebarFilter::All));
    let (rows, _) = sidebar.attention_frame();
    let (_, bounds) = rows.iter().find(|(name, _)| name == &plain).unwrap();
    assert!(
        bounds[0] >= 0.0
            && bounds[1] >= 0.0
            && bounds[2] > bounds[0]
            && bounds[3] > bounds[1]
            && bounds[2] <= f64::from(sidebar.bounds.width)
            && bounds[3] <= f64::from(sidebar.bounds.height)
    );
    let actions = sidebar.click(
        mouse::Button::Left,
        Point::new(
            ((bounds[0] + bounds[2]) / 2.0) as f32,
            ((bounds[1] + bounds[3]) / 2.0) as f32,
        ),
    );
    assert!(
        actions
            .contains(&project_heading_action(&sidebar.model.projects[0], &sidebar.state).unwrap()),
        "the unchanged actual Folder control folds it, as a repository's does"
    );
}

#[test]
fn compact_folder_root_badge_survives_a_visible_channel() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let root = compact_attention_terminal(CardId::new());
    let mut durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![root.clone()].into(),
        card_scopes: [(root.id, folder.repository.clone())].into_iter().collect(),
        ..Default::default()
    });
    let mut state = expanded_worktree_state();
    state.set_card_activity(
        root.id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );

    // Creating and selecting a channel leaves the running root terminal
    // outside it. Its completion arrives while that empty channel is current.
    let channel = crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: folder.id,
        title: "Child work".into(),
        ordinal: 1,
        shared: true,
        cards: Vec::new(),
        focused: None,
        checkout: None,
    };
    folder.channels.push(SidebarChannel::new(
        channel.id,
        channel.title.clone(),
        true,
        None,
        false,
        0,
        true,
        1,
    ));
    Arc::make_mut(&mut durable).active_channel = Some(channel.id);
    Arc::make_mut(&mut durable).channels.push(channel.clone());
    let mut model = SidebarModel::ready(SidebarMode::Compact, vec![folder]);
    state.clear_agent_activity(root.id);
    state.observe_card_update(root.id);
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.filter(), SidebarFilter::All);
    assert!(state.query().is_empty());
    assert!(!durable.channels[0].cards.contains(&root.id));
    assert_eq!(state.project_attention(channel.project_id).unread, 1);
    assert_eq!(
        drawn_rows(&model, &state, true),
        vec![
            SelectionRow::Project(channel.project_id),
            SelectionRow::Channel(channel.id),
        ],
        "the selected channel is drawn, and the Folder root has no pane row"
    );
    let unread_dots = |model: &SidebarModel, state: &SidebarState| {
        rail_unread_dots(project_list(model, state, true, false))
    };
    assert_eq!(
        unread_dots(&model, &state),
        1,
        "the compact Folder chip must show the root's unread completion"
    );

    // The channel's own news belongs on its row, leaving only the root's
    // news on the chip rather than repeating the full project count there.
    let child = compact_attention_terminal(CardId::new());
    Arc::make_mut(&mut durable).cards.push(child.clone());
    Arc::make_mut(&mut durable).channels[0].cards.push(child.id);
    model.projects[0].channels[0] = model.projects[0].channels[0]
        .clone()
        .with_attention(AttentionSummary::card(None, true, None));
    state.observe_card_update(child.id);
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.project_attention(channel.project_id).unread, 2);
    assert_eq!(unread_dots(&model, &state), 2, "the row's and the chip's");

    state.apply(&SidebarAction::ToggleProject(channel.project_id));
    assert_eq!(unread_dots(&model, &state), 1, "folded, the chip's alone");
    state.apply(&SidebarAction::ToggleProject(channel.project_id));
    model.projects[0].channels[0] =
        model.projects[0].channels[0]
            .clone()
            .with_attention(AttentionSummary::card(
                None,
                true,
                Some(UpdateConcern::Unconfirmed),
            ));
    end_without_outcome(&mut state, root.id);
    refresh_attention(&mut state, &mut model, &durable);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        drawn_rows(&model, &state, true),
        vec![
            SelectionRow::Project(channel.project_id),
            SelectionRow::Channel(channel.id),
            SelectionRow::Card(root.id),
        ]
    );

    // A root pane that is only working is listed under Working, so the
    // Attention list's chip must not repeat it as a spinner.
    let busy = compact_attention_terminal(CardId::new());
    Arc::make_mut(&mut durable).cards.push(busy.clone());
    Arc::make_mut(&mut durable)
        .card_scopes
        .insert(busy.id, model.projects[0].repository.clone());
    state.set_card_activity(
        busy.id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(state.project_attention(channel.project_id).working, 1);
    assert!(
        in_progress_rows(&model, &state, true)
            .iter()
            .any(|row| matches!(row.item, InProgressItem::Card(card) if card.id == busy.id)),
        "the working root pane has its own In progress row"
    );
    assert!(
        !draws_work_spinner(&project_section(&model, &state, channel.project_id, true)),
        "the compact Folder chip must not repeat In progress work"
    );
}

#[test]
fn folder_root_attention_does_not_duplicate_children_or_change_git_headers() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut sidebar = Sidebar::roomy();
    let mut folder = project().with_kind(ProjectKind::Folder);
    folder.worktrees.clear();
    let key = folder.folder_key().unwrap();
    let root = compact_attention_terminal(CardId::new());
    let child = compact_attention_terminal(CardId::new());
    let channel = crate::model::ProjectChannel {
        title_source: Default::default(),
        id: ChannelId::new(),
        project_id: folder.id,
        title: "Child work".into(),
        ordinal: 1,
        shared: true,
        cards: vec![child.id],
        focused: None,
        checkout: None,
    };
    folder.channels.push(
        SidebarChannel::new(
            channel.id,
            channel.title.clone(),
            false,
            Some(ActivityState::Waiting),
            true,
            1,
            true,
            1,
        )
        .with_attention(AttentionSummary::card(
            Some(ActivityState::Waiting),
            true,
            None,
        )),
    );
    let durable = Arc::new(crate::model::WorkspaceState {
        cards: vec![root.clone(), child.clone()].into(),
        channels: vec![channel],
        card_scopes: std::collections::HashMap::from([(root.id, folder.repository.clone())]).into(),
        ..Default::default()
    });
    *sidebar.model.projects = vec![folder.clone()];
    sidebar.state.observe_card_update(root.id);
    sidebar.state.observe_card_update(child.id);
    sidebar.state.set_card_activity(
        root.id,
        Activity::new(Provider::Omp, ActivityState::Working),
    );
    sidebar.state.set_card_activity(
        child.id,
        Activity::new(Provider::Omp, ActivityState::Waiting),
    );
    sidebar
        .state
        .refresh_attention_projection(&durable, &sidebar.model.projects);
    assert_eq!(
        sidebar.state.worktree_attention(folder.id, key.worktree_id),
        AttentionSummary::card(Some(ActivityState::Working), true, None)
    );
    assert_eq!(
        sidebar.state.project_attention(folder.id),
        AttentionSummary {
            unread: 2,
            working: 1,
            waiting: 1,
            ..AttentionSummary::default()
        }
    );
    let plain = format!("Project {}", folder.name);
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter()
            .any(|(name, _)| name == &format!("{plain}, 1 agent working, 1 unread chat"))
    );
    assert!(
        !rows
            .iter()
            .any(|(name, _)| name.starts_with(&plain) && name.contains("waiting for your input")),
        "expanded root does not repeat the child's aggregate wait"
    );
    assert!(
        rows.iter()
            .any(|(name, _)| name.starts_with("Open channel Child work"))
    );
    // The root's count is said by the header's name, the channel's by its
    // row's own, and neither badge's digits are read again.
    assert_eq!(
        rows.iter()
            .filter(|(name, _)| name.ends_with(", 1 unread chat"))
            .count(),
        2,
        "expanded Folder root and channel each render only their own unread count: {rows:?}"
    );
    assert!(!rows.iter().any(|(name, _)| name == "1"), "{rows:?}");
    assert!(
        !rows.iter().any(|(name, _)| name == "2"),
        "the project aggregate is not repeated above its expanded children"
    );
    // A Folder has no checkouts to hide: hiding them still draws its
    // channels, so its header keeps the same root-only news.
    let display = std::mem::replace(
        &mut sidebar.state.nav.sidebar_worktrees,
        crate::settings::SidebarWorktrees::Hidden,
    );
    let (rows, _) = sidebar.attention_frame();
    assert!(
        rows.iter()
            .any(|(name, _)| name == &format!("{plain}, 1 agent working, 1 unread chat"))
    );
    assert_eq!(
        rows.iter()
            .filter(|(name, _)| name.ends_with(", 1 unread chat"))
            .count(),
        2,
        "with checkouts hidden, the root and channel still render only their own unread count"
    );
    assert!(!rows.iter().any(|(name, _)| name == "1"), "{rows:?}");
    assert!(!rows.iter().any(|(name, _)| name == "2"));
    sidebar.state.nav.sidebar_worktrees = display;
    sidebar
        .state
        .apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    sidebar
        .state
        .apply(&SidebarAction::ToggleProject(folder.id));
    let (rows, _) = sidebar.attention_frame();
    let collapsed = format!("{plain}, 1 channel, 1 agent waiting for your input, 2 unread chats");
    assert!(
        rows.iter().any(|(name, _)| name == &collapsed),
        "collapsed header retains the existing full-project aggregate: {rows:?}"
    );
    // The same header policy for Git is unchanged: expanded worktree rows
    // own the news, while a collapsed Attention header aggregates it.
    sidebar.model.projects[0].kind = ProjectKind::Git;
    let (rows, _) = sidebar.attention_frame();
    assert!(rows.iter().any(|(name, _)| name == &collapsed), "{rows:?}");
    sidebar
        .state
        .apply(&SidebarAction::ToggleProject(folder.id));
    let (rows, _) = sidebar.attention_frame();
    assert!(rows.iter().any(|(name, _)| name == &plain));
    assert!(
        !rows
            .iter()
            .any(|(name, _)| name.starts_with(&plain) && name.contains("working"))
    );
}

/// A project whose checkout could not be read is still a row, and that row
/// offers exactly one thing: reading it again. Its worktrees, channels and
/// pull requests came from the read that failed, so nothing built from
/// them may be pressable.
#[test]
fn folder_projects_remain_selectable_without_git_actions_in_both_sidebar_modes() {
    let renderer = headless_renderer();
    let mut entry = project().with_kind(ProjectKind::Folder);
    entry.worktrees.clear();
    entry.channels.clear();
    entry.panes.clear();
    entry.revoke_github();
    // A folder with nothing under its heading has nothing to fold, so its
    // heading opens it; once it holds a channel, its heading folds it.
    let state = SidebarState::default();
    let open = project_heading_action(&entry, &state).unwrap();
    let empty = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    entry.channels.push(SidebarChannel::new(
        ChannelId::from_uuid(Uuid::from_u128(21)),
        "Draft the notes".into(),
        false,
        None,
        true,
        1,
        true,
        1,
    ));
    let toggle = project_heading_action(&entry, &state).unwrap();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&empty, &state, compact, false));
        assert!(actions.contains(&open), "{actions:?}");
        assert!(!actions.contains(&toggle), "{actions:?}");
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(actions.contains(&toggle), "{actions:?}");
        assert!(!actions.contains(&open), "{actions:?}");
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, SidebarAction::NewWorktree { .. }))
        );
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(!names.iter().any(|name| name.starts_with("New worktree")));
    }
}

/// Clicking a repository just added, with only its own checkout, opens it:
/// folding nothing left the next message going to the project before it.
#[test]
fn a_repository_with_nothing_under_its_heading_opens() {
    let mut entry = project();
    entry.worktrees.truncate(1);
    entry.worktrees[0].path = entry.repository.clone();
    entry.channels.clear();
    entry.panes.clear();
    let mut shown = SidebarState::default();
    shown.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Expanded);
    let mut hidden = SidebarState::default();
    hidden.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Hidden);
    assert!(heading_opens(&entry, &shown));
    // An open pane has a row in place of the checkouts, or its checkout's.
    let mut with_pane = entry.clone();
    with_pane.panes.push(quiet_pane());
    assert!(!heading_opens(&with_pane, &shown));
    assert!(!heading_opens(&with_pane, &hidden));
    // Another worktree is a row to fold, where checkouts have rows.
    entry.worktrees.push(worktree(3, "fix-sidebar", true));
    assert!(!heading_opens(&entry, &shown));
    assert!(heading_opens(&entry, &hidden));
}

fn heading_opens(project: &SidebarProject, state: &SidebarState) -> bool {
    navigation::Activation::project_heading(project, state.listed_under(project))
        .unwrap()
        .opens_workspace()
}

fn quiet_pane() -> SidebarCard {
    SidebarCard::new(
        CardId::from_uuid(Uuid::from_u128(93)),
        "Fix login".into(),
        false,
        None,
        AttentionSummary::default(),
    )
}

/// The projects list gives a folder's open panes no rows, so with a chat open
/// in it there is still nothing under its heading: pressing that folded
/// nothing, and the folder no longer opened.
#[test]
fn a_folder_opens_until_something_is_listed_under_its_heading() {
    let renderer = headless_renderer();
    let mut entry = project().with_kind(ProjectKind::Folder);
    let id = entry.id;
    entry.worktrees.clear();
    entry.channels.clear();
    entry.panes = vec![quiet_pane()];
    let pane = SelectionRow::Card(entry.panes[0].id);
    let mut with_channel = entry.clone();
    let channel = ChannelId::from_uuid(Uuid::from_u128(21));
    with_channel.channels.push(SidebarChannel::new(
        channel,
        "Draft the notes".into(),
        false,
        None,
        false,
        0,
        false,
        1,
    ));
    let heading = SelectionRow::Project(id);
    for mode in [
        crate::settings::SidebarWorktrees::Hidden,
        crate::settings::SidebarWorktrees::Expanded,
    ] {
        let mut state = SidebarState::default();
        state.set_sidebar_worktrees(mode);
        for (entry, rows) in [
            (&entry, vec![heading]),
            (&with_channel, vec![heading, SelectionRow::Channel(channel)]),
        ] {
            let opens = rows.len() == 1;
            assert_eq!(heading_opens(entry, &state), opens, "{mode:?}");
            let press = project_heading_action(entry, &state).unwrap();
            let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
            assert_eq!(visible_selection_rows(&model, &state, false), rows);
            for compact in [false, true] {
                let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
                assert!(
                    actions.contains(&press),
                    "{mode:?} compact {compact}: {actions:?}"
                );
            }
        }
    }

    // The Attention list names a folder's pane that needs the person, which
    // its heading folds.
    entry.panes[0].attention.waiting = 1;
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(!heading_opens(&entry, &state));
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [heading, pane]
    );
}

#[test]
fn an_unreadable_project_keeps_its_row_and_offers_try_again_and_remove() {
    let renderer = headless_renderer();
    let mut entry = project();
    entry.unreachable = Some("fatal: not a git repository".into());
    let state = SidebarState::default();
    let reload = project_heading_action(&entry, &state).unwrap();
    let remove = SidebarAction::ProjectCommand {
        project_id: entry.id,
        worktree_id: None,
        command: ProjectCommand::Remove,
    };
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(
            actions.contains(&reload),
            "compact {compact}: the row cannot be read again: {actions:?}"
        );
        // The rail has no room for Remove beside the chip; its context menu
        // offers it there.
        assert_eq!(
            actions.contains(&remove),
            !compact,
            "compact {compact}: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .all(|action| *action == reload || *action == remove),
            "compact {compact}: an unreadable project offered more than its recovery: {actions:?}"
        );
        assert!(
            frame_enter_presses(&renderer, body(&model, &state, compact, true)).is_empty(),
            "compact {compact}: the recovery stays withheld while a modal is up"
        );
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name
                == "Couldn’t read project Cagents. Fatal: not a git repository. Try again"),
            "compact {compact}: no accessible name reports the failure: {names:?}"
        );
    }
}

/// Pressing the header of a project that could not be read folds the rows
/// under it, or reads it again when no row is drawn there.
#[test]
fn an_unreadable_projects_header_retries_where_there_is_nothing_to_fold() {
    use crate::settings::SidebarWorktrees::{Expanded, Hidden};
    let mut entry = project();
    entry.unreachable = Some("No folder found at /repo/cagents".into());
    entry.channels.clear();
    entry.worktrees.clear();
    entry.panes = vec![SidebarCard::new(
        CardId::from_uuid(Uuid::from_u128(93)),
        "Fix login".into(),
        false,
        None,
        AttentionSummary::default(),
    )];
    assert_eq!(entry.stand_in(), None);
    let presses = |entry: &SidebarProject, checkouts, filter| {
        let mut state = SidebarState::default();
        state.set_sidebar_worktrees(checkouts);
        state.apply(&SidebarAction::SetFilter(filter));
        navigation::Activation::project_heading(entry, state.listed_under(entry)).map(|heading| {
            heading
                .heading_action(&navigation::Current::Project(entry))
                .expect("a heading acts")
        })
    };
    let retry = SidebarAction::RefreshProject {
        project_id: entry.id,
        repository: entry.repository.clone(),
    };
    let fold = SidebarAction::ToggleProject(entry.id);
    let all = SidebarFilter::All;
    assert_eq!(presses(&entry, Expanded, all), Some(retry.clone()));
    // Hidden checkouts give the panes rows, but a folder has none to hide.
    assert_eq!(presses(&entry, Hidden, all), Some(fold.clone()));
    let folder = entry.clone().with_kind(ProjectKind::Folder);
    for checkouts in [Expanded, Hidden] {
        assert_eq!(presses(&folder, checkouts, all), Some(retry.clone()));
    }

    let mut listed = entry.clone();
    listed.worktrees = project().worktrees;
    assert_eq!(presses(&listed, Expanded, all), Some(fold.clone()));

    // The Attention list names the panes that need the person, whatever the
    // project's kind and however its checkouts show.
    let attention = SidebarFilter::Attention;
    for project in [&entry, &folder] {
        for checkouts in [Expanded, Hidden] {
            assert_eq!(
                presses(project, checkouts, attention),
                Some(retry.clone()),
                "a quiet pane has no row there"
            );
            let mut waiting = project.clone();
            waiting.panes[0].attention.waiting = 1;
            assert_eq!(presses(&waiting, checkouts, attention), Some(fold.clone()));
        }
    }
    // It lists no checkouts, and only the channels that need the person.
    assert_eq!(presses(&listed, Expanded, attention), Some(retry.clone()));
    let mut quiet = entry.clone();
    quiet.channels = display_project().channels;
    quiet.channels.truncate(1);
    assert!(!quiet.channels[0].needs_attention());
    assert_eq!(presses(&quiet, Expanded, all), Some(fold.clone()));
    assert_eq!(presses(&quiet, Expanded, attention), Some(retry.clone()));
    quiet.channels[0].attention.waiting = 1;
    assert_eq!(presses(&quiet, Expanded, attention), Some(fold.clone()));

    entry.reloading = true;
    assert_eq!(
        presses(&entry, Expanded, all),
        None,
        "it is being read already"
    );
}

/// The first folder a person picks has no row to carry its failure, and
/// `Refresh` with no project opens the folder picker.
#[test]
fn a_first_folder_that_fails_offers_to_choose_one() {
    let renderer = headless_renderer();
    let state = SidebarState::default();
    let model = SidebarModel::error(SidebarMode::Expanded, "/mnt/notes is not a folder");
    for (compact, label) in [
        (false, "Choose a folder"),
        (
            true,
            "Couldn’t open the folder. /mnt/notes is not a folder. Choose a folder",
        ),
    ] {
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(names.iter().any(|name| name == label), "{names:?}");
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(actions.contains(&SidebarAction::Refresh), "{actions:?}");
    }
}

/// The folder going away takes none of the person's work with it: the
/// project's channels and open panes stay listed, and reachable by keyboard,
/// under the reason and its two ways out (#1114).
#[test]
fn an_unreadable_project_lists_its_channels_and_panes_under_the_reason() {
    let renderer = headless_renderer();
    let mut entry = display_project();
    let id = entry.id;
    let pane = CardId::from_uuid(Uuid::from_u128(93));
    entry.panes.push(SidebarCard::new(
        pane,
        "Fix login".into(),
        false,
        None,
        AttentionSummary::default(),
    ));
    entry.unreachable = Some("No folder found at /repo/cagents".into());
    assert_eq!(entry.stand_in(), None);
    let retry = SidebarAction::RefreshProject {
        project_id: id,
        repository: entry.repository.clone(),
    };
    let remove = SidebarAction::ProjectCommand {
        project_id: id,
        worktree_id: None,
        command: ProjectCommand::Remove,
    };
    let channels = [entry.channels[0].id, entry.channels[1].id].map(SelectionRow::Channel);
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    state.set_sidebar_worktrees(crate::settings::SidebarWorktrees::Hidden);
    let fold = project_heading_action(&model.projects[0], &state).unwrap();
    assert_ne!(fold, retry);

    let rows = visible_selection_rows(&model, &state, false);
    assert_eq!(rows[0], SelectionRow::Project(id));
    for row in channels.into_iter().chain([SelectionRow::Card(pane)]) {
        assert!(rows.contains(&row), "{row:?} is out of reach: {rows:?}");
    }
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(actions.contains(&fold), "compact {compact}: {actions:?}");
        // The rail offers both from the chip's context menu.
        for action in [&retry, &remove] {
            assert_eq!(
                actions.contains(action),
                !compact,
                "compact {compact}: {actions:?}"
            );
        }
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name
                .contains("Couldn’t read this project. No folder found at /repo/cagents.")),
            "compact {compact}: {names:?}"
        );
    }
    let reason = "Couldn’t read this project. No folder found at /repo/cagents.";
    let texts = drawn_texts(project_list(&model, &state, false, false), 320.0);
    let y = |label: &str| {
        texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label} is not drawn: {texts:?}"))
            .1
            .y
    };
    assert!(y("Cagents") < y(reason) && y(reason) < y("Try again"));
    for row in ["Planning", "Review", "Fix login"] {
        assert!(y("Try again") < y(row), "{row} is above the reason");
    }

    // A read under way withholds only the retry.
    model.projects[0].reloading = true;
    let actions = frame_enter_presses(&renderer, body(&model, &state, false, false));
    assert!(!actions.contains(&retry) && actions.contains(&remove));
    model.projects[0].reloading = false;

    // Folding puts away the rows and keeps the reason.
    state.apply(&SidebarAction::ToggleProject(id));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [SelectionRow::Project(id)]
    );
    let texts = drawn_texts(project_list(&model, &state, false, false), 320.0);
    assert!(texts.iter().any(|(text, _)| text == reason), "{texts:?}");
    state.apply(&SidebarAction::ToggleProject(id));

    // A search finds a pane of it, and the Attention list keeps the project
    // though none of its rows needs anyone.
    state.apply(&SidebarAction::SearchChanged("Fix login".into()));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [SelectionRow::Project(id), SelectionRow::Card(pane)]
    );
    state.apply(&SidebarAction::SearchChanged(String::new()));
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        [SelectionRow::Project(id)]
    );
}

/// A shared project this computer has not read yet is drawn as an
/// unreadable project is (#6523): the same name, reason, Try again and
/// Remove, rather than a dim row with no way out of it.
#[test]
fn an_unavailable_shared_project_recovers_as_an_unreadable_project_does() {
    let renderer = headless_renderer();
    let mut model = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    let state = SidebarState::default();
    let empty = sidebar_props(&model, &state);
    model.unavailable_projects.push(UnavailableProject {
        name: "Shared tools".into(),
        repository: "/mnt/tools".into(),
        reason: "No folder found at /mnt/tools".into(),
        detail: None,
        reloading: false,
    });
    assert_ne!(sidebar_props(&model, &state), empty);
    let retry = SidebarAction::RetryUnavailableProject("/mnt/tools".into());
    let remove = SidebarAction::RemoveUnavailableProject("/mnt/tools".into());
    for compact in [false, true] {
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name
                == "Couldn’t read project Shared tools. No folder found at /mnt/tools. Try again"),
            "compact {compact}: {names:?}"
        );
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(actions.contains(&retry), "compact {compact}: {actions:?}");
        assert_eq!(
            actions.contains(&remove),
            !compact,
            "compact {compact}: {actions:?}"
        );
        assert!(
            frame_enter_presses(&renderer, body(&model, &state, compact, true)).is_empty(),
            "compact {compact}: the recovery stays withheld while a modal is up"
        );
        let mut searching = SidebarState::default();
        searching.nav.controls_expanded = true;
        searching.nav.query = "unrelated".into();
        let names = accessible_names(&renderer, body(&model, &searching, compact, false));
        assert!(!names.iter().any(|name| name.contains("Shared tools")));
    }

    model.unavailable_projects[0].reloading = true;
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(!actions.contains(&retry), "compact {compact}: {actions:?}");
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name.ends_with("Trying again")),
            "compact {compact}: {names:?}"
        );
    }
}

/// Both kinds of unavailable row start their reason where the project's
/// name starts, rather than at the sidebar's edge (#6523).
#[test]
fn an_unavailable_rows_reason_is_aligned_with_its_name() {
    let mut unreadable = project();
    unreadable.unreachable = Some("No folder found at /work/cagents".into());
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![unreadable]);
    model.unavailable_projects.push(UnavailableProject {
        name: "Shared tools".into(),
        repository: "/mnt/tools".into(),
        reason: "No folder found at /mnt/tools".into(),
        detail: None,
        reloading: false,
    });
    let texts = drawn_texts(
        project_list(&model, &SidebarState::default(), false, false),
        320.0,
    );
    let left = |label: &str| {
        texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label} is not drawn: {texts:?}"))
            .1
            .x
    };
    for (name, reason) in [
        (
            "Cagents",
            "Couldn’t read this project. No folder found at /work/cagents.",
        ),
        (
            "Shared tools",
            "Couldn’t read this project. No folder found at /mnt/tools.",
        ),
    ] {
        assert!(
            (left(name) - left(reason)).abs() < 0.5,
            "{name} starts at {}, its reason at {}",
            left(name),
            left(reason)
        );
        assert!(
            (left(name) - left("Try again")).abs() < design::list::TEXT_INDENT,
            "{name}'s actions are not under it: {texts:?}"
        );
    }
}

/// A dialog disables an unavailable row's Try again and Remove… without
/// dropping either, so the row keeps its shape under the dialog (#7465).
#[test]
fn an_unavailable_row_keeps_both_actions_drawn_under_a_dialog() {
    let mut unreadable = project();
    unreadable.unreachable = Some("No folder found at /work/cagents".into());
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![unreadable]);
    model.unavailable_projects.push(UnavailableProject {
        name: "Shared tools".into(),
        repository: "/mnt/tools".into(),
        reason: "No folder found at /mnt/tools".into(),
        detail: None,
        reloading: false,
    });
    let state = SidebarState::default();
    let drawn = |modal_open: bool| {
        let mut texts = drawn_texts(project_list(&model, &state, false, modal_open), 320.0);
        texts.retain(|(text, _)| text == "Try again" || text == "Remove…");
        texts
    };
    let open = drawn(false);
    assert_eq!(
        open.iter().filter(|(text, _)| text == "Remove…").count(),
        2,
        "{open:?}"
    );
    assert_eq!(drawn(true), open, "a dialog moves or drops a row's action");
    let renderer = headless_renderer();
    assert!(
        frame_enter_presses(&renderer, body(&model, &state, false, true)).is_empty(),
        "the dialog still withholds both"
    );
}

/// An unavailable project is drawn where its project will sort once it
/// loads, in the shared order and otherwise by path, so it does not jump
/// when it recovers (#6523).
#[test]
fn an_unavailable_project_stands_where_it_will_sort_once_it_loads() {
    let listed = |id: u128, name: &str| {
        SidebarProject::new(
            ProjectId::from_uuid(Uuid::from_u128(id)),
            RepositoryId(Uuid::from_u128(id)),
            name.into(),
            PathBuf::from(format!("/work/{name}")),
            Vec::new(),
            Vec::new(),
        )
    };
    let mut model = SidebarModel::ready(
        SidebarMode::Expanded,
        vec![listed(1, "api"), listed(2, "web")],
    );
    model.unavailable_projects.push(UnavailableProject {
        name: "docs".into(),
        repository: "/work/docs".into(),
        reason: "No folder found at /work/docs".into(),
        detail: None,
        reloading: false,
    });
    // Each project's row, top to bottom, by the label it draws: its name, or
    // in the rail its initials.
    let order = |model: &SidebarModel, compact: bool| {
        let texts = drawn_texts(
            project_list(model, &SidebarState::default(), compact, false),
            if compact { COMPACT_WIDTH } else { 320.0 },
        );
        let mut rows = ["api", "docs", "web"]
            .into_iter()
            .map(|project| {
                let label = if compact {
                    project_identity(project).0
                } else {
                    project.to_owned()
                };
                let (_, bounds) = texts
                    .iter()
                    .find(|(text, _)| *text == label)
                    .unwrap_or_else(|| panic!("{label} is not drawn: {texts:?}"));
                (bounds.y, project)
            })
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| left.0.total_cmp(&right.0));
        rows.into_iter()
            .map(|(_, project)| project)
            .collect::<Vec<_>>()
    };
    for compact in [false, true] {
        // Nobody arranged the projects: by path.
        assert_eq!(order(&model, compact), ["api", "docs", "web"]);
    }
    let ranks = [("/work/web", 0), ("/work/docs", 1), ("/work/api", 2)]
        .into_iter()
        .map(|(path, rank)| (Path::new(path), rank))
        .collect();
    assert!(model.apply_shared_project_order(&ranks));
    for compact in [false, true] {
        assert_eq!(order(&model, compact), ["web", "docs", "api"]);
    }
    // An unranked project follows every ranked one, as it will once listed.
    let ranks = [("/work/web", 0), ("/work/api", 1)]
        .into_iter()
        .map(|(path, rank)| (Path::new(path), rank))
        .collect();
    model.apply_shared_project_order(&ranks);
    assert_eq!(order(&model, false), ["web", "api", "docs"]);
    // This window's own order ranks the projects it holds.
    model.apply_project_order(&[
        ProjectId::from_uuid(Uuid::from_u128(2)),
        ProjectId::from_uuid(Uuid::from_u128(1)),
    ]);
    assert_eq!(order(&model, false), ["web", "api", "docs"]);
    model.apply_project_order(&[]);
    assert_eq!(order(&model, false), ["api", "docs", "web"]);
    // A first reorder arranges the order drawn, so the unavailable project
    // keeps its place in it.
    assert_eq!(
        model.listed_repositories(),
        ["/work/api", "/work/docs", "/work/web"].map(PathBuf::from)
    );
    // Search results follow their score, with unavailable matches after them.
    let mut state = SidebarState::default();
    state.nav.query = "/work/".into();
    let texts = drawn_texts(project_list(&model, &state, false, false), 320.0);
    let y = |label: &str| {
        texts
            .iter()
            .find(|(text, _)| text == label)
            .unwrap_or_else(|| panic!("{label} is not drawn: {texts:?}"))
            .1
            .y
    };
    assert!(y("docs") > y("api") && y("docs") > y("web"), "{texts:?}");
}

/// The navigation cache sees a new order even when no listed project moves,
/// since an unavailable project's place can change alone.
#[test]
fn a_new_order_that_moves_only_an_unavailable_project_redraws_the_list() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    model.unavailable_projects.push(UnavailableProject {
        name: "docs".into(),
        repository: "/work/docs".into(),
        reason: "No folder found at /work/docs".into(),
        detail: None,
        reloading: false,
    });
    let state = SidebarState::default();
    let repository = model.projects[0].repository.clone();
    let first = [(repository.as_path(), 0)].into_iter().collect();
    model.apply_shared_project_order(&first);
    let before = sidebar_props(&model, &state);
    assert_eq!(sidebar_props(&model, &state), before);
    model.apply_shared_project_order(&first);
    assert_eq!(sidebar_props(&model, &state), before, "an unchanged order");
    let docs_first = [(Path::new("/work/docs"), 0), (repository.as_path(), 1)]
        .into_iter()
        .collect();
    assert!(!model.apply_shared_project_order(&docs_first));
    assert_ne!(sidebar_props(&model, &state), before);
}

#[test]
fn a_read_already_in_flight_withholds_the_retry_and_says_so() {
    let renderer = headless_renderer();
    let mut entry = project();
    entry.unreachable = Some("fatal: not a git repository".into());
    entry.reloading = true;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let state = SidebarState::default();
    for compact in [false, true] {
        // Remove stays: a read in flight is no reason to keep the project.
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(
            actions.iter().all(|action| matches!(
                action,
                SidebarAction::ProjectCommand {
                    command: ProjectCommand::Remove,
                    ..
                }
            )),
            "compact {compact}: a retry was offered while a read was already running: {actions:?}"
        );
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names.iter().any(|name| name
                == "Couldn’t read project Cagents. Fatal: not a git repository. Trying again"),
            "compact {compact}: nothing reports that the read is running: {names:?}"
        );
    }
}

/// A project whose read ran into the window's outage is not shown as its own
/// failure (#7245). With what it last listed, it shows that, as any project
/// does; with nothing listed, it says quietly that it loads once the device
/// is back. Neither offers a Try again that could only fail the same way.
#[test]
fn a_project_waiting_on_its_device_keeps_its_listing_or_waits_quietly() {
    let renderer = headless_renderer();
    let mut entry = project();
    entry.unreachable = Some("lost the connection to studio".into());
    entry.awaiting = Some("studio".into());
    let state = expanded_worktree_state();
    // What Try again presses for the same row once the device answers.
    let retry = project_heading_action(
        &SidebarProject {
            awaiting: None,
            ..entry.clone()
        },
        &state,
    )
    .unwrap();
    let fold = project_heading_action(&entry, &state).unwrap();
    assert_ne!(fold, retry);
    let failure = |name: &String| name.starts_with("Couldn’t read");

    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    for compact in [false, true] {
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            !names.iter().any(failure),
            "compact {compact}: the outage was shown as the project's failure: {names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("fix-sidebar")),
            "compact {compact}: the last listing's worktrees are not drawn: {names:?}"
        );
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(
            actions.contains(&fold),
            "compact {compact}: the last listing does not fold as a project's: {actions:?}"
        );
        assert!(
            !actions.contains(&retry),
            "compact {compact}: a read was offered during the outage: {actions:?}"
        );
    }
    let names = accessible_names(&renderer, body(&model, &state, false, false));
    assert!(
        names.iter().any(|name| name == "Project Cagents"),
        "the project's own header is not drawn: {names:?}"
    );

    entry.worktrees.clear();
    entry.channels.clear();
    assert_eq!(entry.stand_in(), Some(StandIn::Waiting("studio")));
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    for compact in [false, true] {
        assert!(
            frame_enter_presses(&renderer, body(&model, &state, compact, false)).is_empty(),
            "compact {compact}: a project with nothing to show offered a control"
        );
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        assert!(
            names
                .iter()
                .any(|name| name == "Project Cagents loads once studio is back"),
            "compact {compact}: nothing says what the project waits for: {names:?}"
        );
        assert!(!names.iter().any(failure), "compact {compact}: {names:?}");
    }
}

#[test]
fn a_filter_cannot_hide_a_project_that_cannot_be_read() {
    let mut entry = project();
    entry.unreachable = Some("fatal: not a git repository".into());
    let id = entry.id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    for filter in [SidebarFilter::All, SidebarFilter::Attention] {
        let mut state = SidebarState::default();
        state.nav.filter = filter;
        assert_eq!(
            filtered_projects(&model, &state, false)
                .iter()
                .map(|project| project.project.id)
                .collect::<Vec<_>>(),
            vec![id],
            "{filter:?} hid the project that cannot be read"
        );
    }
}

#[test]
fn a_running_worktree_operation_stays_cancellable_on_a_project_that_cannot_be_read() {
    let renderer = headless_renderer();
    let mut entry = project();
    let operation = crate::model::OperationId::new();
    entry.unreachable = Some("fatal: not a git repository".into());
    entry.operations.push(WorktreeOperationRow {
        id: operation,
        label: "review".into(),
        detail: "Running git".into(),
        phase: WorktreeOperationPhase::Working,
        cancellable: true,
        reopenable: false,
    });
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let state = SidebarState::default();
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(
            actions.contains(&SidebarAction::CancelWorktreeOperation(operation)),
            "compact {compact}: a running operation lost its cancel: {actions:?}"
        );
    }
}

/// A deletion runs behind its row (#264): the row being deleted says so
/// and offers nothing, and one whose deletion failed says why, stays
/// navigable, and offers to run it again.
#[test]
fn a_row_being_deleted_is_inert_and_a_failed_one_offers_a_retry() {
    let renderer = headless_renderer();
    let mut entry = project();
    let project_id = entry.id;
    let (kept, doomed) = (entry.worktrees[0].id, entry.worktrees[1].id);
    let channel = ChannelId::new();
    entry.channels = vec![SidebarChannel::new(
        channel,
        "Investigation".into(),
        false,
        None,
        false,
        1,
        true,
        1,
    )];
    let opens = |actions: &[SidebarAction], id: WorktreeId| {
        actions.iter().any(|action| {
            matches!(action, SidebarAction::ActivateRow(activation)
                if activation.row() == SelectionRow::Worktree(project_id, id))
        })
    };

    entry.worktrees[1].deletion = Some(RowDeletion::Deleting);
    entry.channels[0].deletion = Some(RowDeletion::Deleting);
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    let mut state = expanded_worktree_state();
    state.set_worktrees_with_panes(BTreeSet::from([(project_id, kept)]));
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(opens(&actions, kept), "compact {compact}: {actions:?}");
        assert!(
            !opens(&actions, doomed),
            "compact {compact}: a worktree being deleted can still be opened"
        );
        assert!(
            !actions.iter().any(
                |action| matches!(action, SidebarAction::ActivateRow(activation)
                if activation.row() == SelectionRow::Channel(channel))
            ),
            "compact {compact}: a channel being deleted can still be opened"
        );
        let names = accessible_names(&renderer, body(&model, &state, compact, false));
        for expected in [
            // Worktree identity retains its literal branch through PR lifecycle.
            "Deleting worktree fix-sidebar",
            "Deleting channel Investigation",
        ] {
            assert!(
                names.iter().any(|name| name == expected),
                "compact {compact}: {expected:?} missing from {names:?}"
            );
        }
    }

    entry.worktrees[1].deletion = Some(RowDeletion::Failed {
        reason: "The worktree has changes".into(),
        can_keep: true,
        review: false,
    });
    entry.channels[0].deletion = Some(RowDeletion::Failed {
        reason: "Daemon unreachable".into(),
        can_keep: true,
        review: false,
    });
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    let actions = frame_enter_presses(&renderer, body(&model, &state, false, false));
    assert!(
        opens(&actions, doomed),
        "a failed deletion leaves the row usable"
    );
    assert!(
        actions.contains(&SidebarAction::RetryWorktreeDeletion {
            project_id,
            worktree_id: doomed,
        }),
        "{actions:?}"
    );
    assert!(
        actions.contains(&SidebarAction::RetryChannelDeletion {
            channel_id: channel
        }),
        "{actions:?}"
    );
    // A failure the user decides to live with can be put away from the row.
    assert!(
        actions.contains(&SidebarAction::DismissWorktreeDeletion {
            project_id,
            worktree_id: doomed,
        }),
        "{actions:?}"
    );
    assert!(
        actions.contains(&SidebarAction::DismissChannelDeletion {
            channel_id: channel
        }),
        "{actions:?}"
    );
    let names = accessible_names(&renderer, body(&model, &state, false, false));
    assert!(
        names
            .iter()
            .any(|name| name == "Keep fix-sidebar and dismiss the failed deletion"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.ends_with("could not be deleted: The worktree has changes")),
        "{names:?}"
    );
    // One that changed after it was confirmed didn't fail.
    entry.worktrees[1].deletion = Some(RowDeletion::Failed {
        reason: "It changed.".into(),
        can_keep: true,
        review: true,
    });
    let changed = SidebarModel::ready(SidebarMode::Expanded, vec![entry.clone()]);
    let names = accessible_names(&renderer, body(&changed, &state, false, false));
    for expected in ["Review deleting fix-sidebar again", "Keep fix-sidebar"] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }
    assert!(
        names
            .iter()
            .any(|name| name.ends_with(", not deleted: It changed.")),
        "{names:?}"
    );
    entry.channels[0].deletion = Some(RowDeletion::Failed {
        reason: "Daemon unreachable".into(),
        can_keep: false,
        review: false,
    });
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let actions = frame_enter_presses(&renderer, body(&model, &state, false, false));
    assert!(actions.contains(&SidebarAction::RetryChannelDeletion {
        channel_id: channel
    }));
    assert!(!actions.contains(&SidebarAction::DismissChannelDeletion {
        channel_id: channel
    }));
}

#[test]
fn a_failed_worktree_operation_offers_dismiss_and_nothing_else() {
    let renderer = headless_renderer();
    let mut entry = project();
    let operation = crate::model::OperationId::new();
    entry.operations.push(WorktreeOperationRow {
        id: operation,
        label: "review".into(),
        detail: "Cancelled before git ran".into(),
        phase: WorktreeOperationPhase::Failed,
        cancellable: false,
        reopenable: false,
    });
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let state = SidebarState::default();
    for compact in [false, true] {
        let actions = frame_enter_presses(&renderer, body(&model, &state, compact, false));
        assert!(
            actions.contains(&SidebarAction::DismissWorktreeOperation(operation)),
            "compact {compact}: a failed operation cannot be dismissed: {actions:?}"
        );
        assert!(
            !actions.contains(&SidebarAction::CancelWorktreeOperation(operation)),
            "compact {compact}: a finished operation still offers cancel: {actions:?}"
        );
    }
}

/// A failure this session started keeps its input: the row reopens it in
/// the dialog to edit, or runs it again, beside dismissing it (#499).
#[test]
fn a_reopenable_failed_worktree_operation_offers_edit_and_retry() {
    let renderer = headless_renderer();
    let mut entry = project();
    let operation = crate::model::OperationId::new();
    entry.operations.push(WorktreeOperationRow {
        id: operation,
        label: "review".into(),
        detail: "destination already exists".into(),
        phase: WorktreeOperationPhase::Failed,
        cancellable: false,
        reopenable: true,
    });
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let state = SidebarState::default();
    let actions = frame_enter_presses(&renderer, body(&model, &state, false, false));
    for action in [
        SidebarAction::EditWorktreeOperation(operation),
        SidebarAction::RetryWorktreeOperation(operation),
        SidebarAction::DismissWorktreeOperation(operation),
    ] {
        assert!(actions.contains(&action), "{action:?} missing: {actions:?}");
    }
    let behind_a_dialog = frame_enter_presses(&renderer, body(&model, &state, false, true));
    assert!(
        !behind_a_dialog.iter().any(|action| matches!(
            action,
            SidebarAction::EditWorktreeOperation(_) | SidebarAction::RetryWorktreeOperation(_)
        )),
        "{behind_a_dialog:?}"
    );
}

#[test]
fn the_sidebar_header_keeps_its_titlebar_gestures_in_every_state() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let state = SidebarState::default();
    // The window is undecorated, so the compact rail is as much of a
    // titlebar as the expanded header, and a dialog does not stop the user
    // moving the window.
    for compact in [false, true] {
        for modal_open in [false, true] {
            let mut element = header(
                &model,
                &state,
                compact,
                false,
                modal_open,
                &crate::settings::KeyboardShortcuts::default(),
            );
            let mut tree = Tree::new(&element);
            let viewport = Rectangle::with_size(Size::new(260.0, 44.0));
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut messages = Vec::new();
            for event in [
                mouse::Event::ButtonPressed(mouse::Button::Right),
                mouse::Event::ButtonReleased(mouse::Button::Right),
            ] {
                element.as_widget_mut().update(
                    &mut tree,
                    &Event::Mouse(event),
                    Layout::new(&node),
                    mouse::Cursor::Available(Point::new(2.0, 2.0)),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
            }
            assert!(
                messages.contains(&SidebarAction::WindowMenu),
                "compact={compact}, modal_open={modal_open}"
            );
        }
    }
}

#[test]
fn compact_search_applies_while_the_popover_is_open() {
    let model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("fix-sidebar".into()));
    let filtered = filtered_projects(&model, &state, true);
    assert_eq!(filtered[0].worktrees.len(), 1);
    assert_eq!(
        filtered[0].worktrees[0].branch.as_deref(),
        Some("fix-sidebar")
    );
    // Dismissing the popover ends it.
    state.apply(&SidebarAction::ToggleControls);
    assert_eq!(
        filtered_projects(&model, &state, true)[0].worktrees.len(),
        2
    );
}

#[test]
fn the_search_input_carries_the_focus_target_the_application_reveals() {
    let mut state = SidebarState::default();
    assert!(
        Tree::new(search(&state, false))
            .find(&search_focus_id())
            .is_some()
    );

    // A query adds the clear action, which must not cost the input the id
    // the application focuses.
    state.apply(&SidebarAction::SearchChanged("cagents".into()));
    assert!(
        Tree::new(search(&state, false))
            .find(&search_focus_id())
            .is_some()
    );
}

#[test]
fn the_search_is_reachable_exactly_when_the_pane_renders_its_input() {
    // The application refuses to focus the input when this is false, so a
    // pane that renders one anyway would leave the shortcut dead, and one
    // that renders none while this is true would blur the focused widget
    // and focus nothing.
    let empty = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    let populated = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleControls);
    assert!(state.controls_expanded());

    for (model, mode) in [
        (&empty, SidebarMode::Compact),
        (&empty, SidebarMode::Expanded),
        (&populated, SidebarMode::Compact),
        (&populated, SidebarMode::Expanded),
    ] {
        let rendered = control_ids(&view(model, &state, mode, DEFAULT_EXPANDED_WIDTH, false))
            .contains(&search_focus_id().to_string());
        assert_eq!(
            search_is_reachable(model, mode),
            rendered,
            "reachability disagrees with the pane at {mode:?} over {} projects",
            model.projects.len()
        );
    }
}

#[test]
fn the_controls_toggle_is_offered_only_where_it_opens_something() {
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleControls);
    let toggle = stable_id("toggle-controls").to_string();
    let offered = |model: &SidebarModel| {
        control_ids(&view(
            model,
            &state,
            SidebarMode::Expanded,
            DEFAULT_EXPANDED_WIDTH,
            false,
        ))
        .contains(&toggle)
    };

    assert!(offered(&SidebarModel::ready(
        SidebarMode::Expanded,
        vec![project()]
    )));
    // The pane renders the controls only for a non-empty project list, and
    // `SidebarModel::error` empties that list, so in either empty state the
    // toggle would offer, and paint itself selected over, a panel that
    // never opens.
    assert!(!offered(&SidebarModel::ready(
        SidebarMode::Expanded,
        Vec::new()
    )));
    assert!(!offered(&SidebarModel::error(
        SidebarMode::Expanded,
        "disk on fire"
    )));
}

#[test]
fn check_status_follows_the_pull_requests_checks() {
    let status = |states: &[&str]| {
        let mut pull_request = crate::github::fixture_pull_request(51);
        pull_request.status_check_rollup = Some(
            states
                .iter()
                .map(
                    |state| crate::github::PullRequestCheckRollup::StatusContext {
                        context: (*state).into(),
                        state: RemoteValue((*state).into()),
                        target_url: None,
                        created_at: None,
                    },
                )
                .collect(),
        );
        // More of them than were listed, and no word from GitHub on the rest.
        let listed = CheckStatus::of(&pull_request);
        pull_request.status_check_count = Some(states.len() as u64 + 1);
        (listed, CheckStatus::of(&pull_request))
    };
    use CheckStatus::{Failing, Passing, Pending, Unknown};
    for (states, expected) in [
        (&["SUCCESS"][..], (Passing, Pending)),
        (&["SKIPPED"], (Passing, Pending)),
        (&["SUCCESS", "QUEUED"], (Pending, Pending)),
        (&["QUEUED", "FAILURE"], (Failing, Failing)),
        (&["SUCCESS", "CANCELLED"], (Failing, Pending)),
        (&["SUCCESS", "NEW_STATE"], (Pending, Pending)),
        (&[], (Unknown, Pending)),
    ] {
        assert_eq!(status(states), expected, "{states:?}");
    }
}

#[test]
fn terminal_pull_request_rows_hide_retained_review_and_check_badges() {
    use cosmic::iced::{
        Color, Rectangle,
        advanced::{
            mouse,
            renderer::{Headless, Style},
        },
    };

    // Draw the actual expanded row and compact rail. Terminal rows with
    // stale remote flags must look exactly like those with no live flags.
    let frame = |row: &SidebarWorktree, compact: bool| {
        let mut renderer = headless_renderer();
        let mut element = worktree_view(
            &project(),
            row,
            false,
            None,
            false,
            GitHubOffer::Ready,
            ProjectMenus::default(),
            WorktreeRowState {
                has_panes: true,
                ..WorktreeRowState::default()
            },
            compact,
            None,
            "",
            true,
        );
        let mut tree = Tree::new(&element);
        let viewport = Rectangle::with_size(Size::new(460.0, WORKTREE_ROW_HEIGHT));
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        element.as_widget().draw(
            &tree,
            &mut renderer,
            &cosmic::Theme::dark(),
            &Style::default(),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &viewport,
        );
        renderer.screenshot(
            Size::new(460, WORKTREE_ROW_HEIGHT as u32),
            1.0,
            Color::BLACK,
        )
    };

    for state in [
        WorktreePullRequestState::Merged,
        WorktreePullRequestState::Closed,
    ] {
        let mut row = project().worktrees.remove(1);
        let mut pr = project().pull_requests.remove(0);
        pr.state = Some(state);
        pr.needs_review = true;
        pr.review_requested_again = true;
        for checks in [
            CheckStatus::Pending,
            CheckStatus::Passing,
            CheckStatus::Failing,
        ] {
            pr.checks = checks;
            row.set_pull_request(pr.clone());
            let terminal = row.pull_request().unwrap();
            assert!(terminal.needs_review);
            assert!(terminal.review_requested_again);
            assert_eq!(terminal.checks, checks, "remote metadata is retained");
            assert!(!worktree_indicators(&row).pending_checks);
            for description in [&row.chrome.accessible_name, &row.chrome.tooltip] {
                assert!(description.contains(match state {
                    WorktreePullRequestState::Merged => "merged",
                    _ => "closed",
                }));
                assert!(!description.contains(", checks "), "{description}");
                assert!(!description.contains("needs your review"), "{description}");
                assert!(
                    !description.contains("review re-requested"),
                    "{description}"
                );
            }
            assert_eq!(
                pull_request_tone(terminal),
                match state {
                    WorktreePullRequestState::Merged => PullRequestTone::Merged,
                    _ => PullRequestTone::Danger,
                }
            );

            let mut cleared = row.clone();
            let mut no_flags = pr.clone();
            no_flags.needs_review = false;
            no_flags.review_requested_again = false;
            no_flags.checks = CheckStatus::Unknown;
            cleared.set_pull_request(no_flags);
            for compact in [false, true] {
                assert_eq!(
                    frame(&row, compact),
                    frame(&cleared, compact),
                    "terminal badges leaked: state={state:?}, checks={checks:?}, compact={compact}"
                );
            }
        }
    }
}

#[test]
fn live_and_reopened_pull_request_rows_keep_review_and_check_status() {
    let mut row = project().worktrees.remove(1);
    let mut pr = project().pull_requests.remove(0);
    pr.needs_review = true;
    pr.review_requested_again = true;
    pr.checks = CheckStatus::Pending;
    for state in [
        None,
        Some(WorktreePullRequestState::Open),
        Some(WorktreePullRequestState::Draft),
    ] {
        pr.state = state;
        row.set_pull_request(pr.clone());
        assert!(worktree_indicators(&row).pending_checks);
        assert!(row.pull_request().unwrap().review_requested());
        assert_eq!(
            row.pull_request().unwrap().active_checks(),
            Some(CheckStatus::Pending)
        );
        assert!(row.chrome.accessible_name.contains(", checks pending"));
        assert!(row.chrome.tooltip.contains(", checks pending"));
        assert!(
            row.chrome
                .accessible_name
                .contains("review re-requested from you")
        );
        assert!(row.chrome.tooltip.contains("review re-requested from you"));
    }

    pr.state = Some(WorktreePullRequestState::Closed);
    row.set_pull_request(pr);
    let mut reopened = row.pull_request().unwrap().clone();
    reopened.state = Some(WorktreePullRequestState::Open);
    reopened.review_requested_again = false;
    row.set_pull_request(reopened);
    assert!(worktree_indicators(&row).pending_checks);
    assert!(row.chrome.accessible_name.contains("needs your review"));
    assert!(row.chrome.tooltip.contains("needs your review"));
    assert!(!row.chrome.accessible_name.contains("review re-requested"));
}

/// A checkout's pull request opens from the project's pull request list;
/// the sidebar row always opens the checkout.
#[test]
fn worktree_rows_open_their_worktree_with_or_without_a_pull_request() {
    let project = project();
    let mut worktree = project.worktrees[0].clone();
    let row = SelectionRow::Worktree(project.id, worktree.id);
    let opens = |worktree: &SidebarWorktree| {
        let action = row_open(navigation::Current::Worktree(&project, worktree));
        assert!(matches!(action, SidebarAction::ActivateRow(activation)
            if activation.opens_workspace() && activation.row() == row));
    };
    worktree.set_pull_request(project.pull_requests[0].clone());
    opens(&worktree);
    worktree.clear_pull_request();
    opens(&worktree);
}

#[test]
fn worktree_pull_requests_require_an_exact_attached_branch_in_the_same_project() {
    let project = project();
    let pull_request = &project.pull_requests[0];
    let attached = worktree(7, &pull_request.head_ref, false);
    assert_eq!(
        matching_pull_request(&attached, &project.pull_requests)
            .map(|pull_request| pull_request.number),
        Some(pull_request.number),
    );
    let other_branch = worktree(8, &format!("{}-other", pull_request.head_ref), false);
    assert!(matching_pull_request(&other_branch, &project.pull_requests).is_none());
    let case_changed = worktree(9, &pull_request.head_ref.to_ascii_uppercase(), false);
    assert!(matching_pull_request(&case_changed, &project.pull_requests).is_none());
    let mut detached = attached.clone();
    detached.detached = true;
    assert!(matching_pull_request(&detached, &project.pull_requests).is_none());
    assert!(matching_pull_request(&attached, &[]).is_none());
}

#[test]
fn fork_branch_collisions_and_missing_identity_never_supply_a_title() {
    let mut project = project();
    let mut row = worktree(7, "fix-sidebar", false);
    let mut foreign = project.pull_requests[0].clone();
    foreign.head_repository.as_mut().unwrap().owner = "another-fork".into();
    assert!(matching_pull_request(&row, &[foreign.clone()]).is_none());
    assert!(matching_pull_request(&row, &project.pull_requests).is_some());
    project.pull_requests[0].head_repository = None;
    assert!(matching_pull_request(&row, &project.pull_requests).is_none());
    // Rebuilding from refreshed data must drop an old incorrect title.
    row.set_pull_request(foreign.clone());
    let rebuilt = SidebarProject::new(
        project.id,
        project.repository_id,
        project.name,
        project.repository,
        vec![row],
        vec![foreign],
    );
    assert!(rebuilt.worktrees[0].pull_request().is_none());
}

#[test]
fn a_unique_open_pr_survives_same_repository_closed_branch_history() {
    let project = project();
    let row = worktree(7, "fix-sidebar", false);
    let mut open = project.pull_requests[0].clone();
    open.state = Some(WorktreePullRequestState::Open);
    let mut merged = open.clone();
    merged.number += 1;
    merged.state = Some(WorktreePullRequestState::Merged);
    assert_eq!(
        matching_pull_request(&row, &[merged, open.clone()])
            .unwrap()
            .number,
        open.number
    );
    let mut other = open.clone();
    other.number += 2;
    assert!(matching_pull_request(&row, &[other, open]).is_none());
}

#[test]
fn sidebar_width_uses_compact_rail_and_clamped_persisted_expansion() {
    assert_eq!(effective_width(SidebarMode::Compact, 320.0), COMPACT_WIDTH);
    assert_eq!(
        effective_width(SidebarMode::Expanded, DEFAULT_EXPANDED_WIDTH),
        DEFAULT_EXPANDED_WIDTH
    );
    assert_eq!(
        effective_width(SidebarMode::Expanded, EXPANDED_WIDTH_MIN - 120.0),
        EXPANDED_WIDTH_MIN
    );
    assert_eq!(
        effective_width(SidebarMode::Expanded, EXPANDED_WIDTH_MAX + 120.0),
        EXPANDED_WIDTH_MAX
    );
    assert_eq!(
        effective_width(SidebarMode::Expanded, f32::NAN),
        DEFAULT_EXPANDED_WIDTH
    );
}

/// #5703: a project is shown and copied as the folder a person knows it by,
/// whatever Git directory keys it.
#[test]
fn a_project_folder_is_its_checkout_whatever_git_directory_keys_it() {
    let row = |path: &str| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None);
    let project = |key: &str, kind, rows: Vec<SidebarWorktree>| {
        SidebarProject::new(
            project_id(1),
            RepositoryId(Uuid::from_u128(10)),
            "lib".into(),
            key.into(),
            rows,
            vec![],
        )
        .with_kind(kind)
    };
    for (key, kind, rows, folder) in [
        // An ordinary checkout, with its rows read or not.
        ("/src/api/.git", ProjectKind::Git, vec![], "/src/api"),
        (
            "/src/api/.git",
            ProjectKind::Git,
            vec![row("/src/api-fix"), row("/src/api")],
            "/src/api",
        ),
        // A submodule's Git directory names none of its rows, so the main
        // checkout is the first row `git worktree list` gives.
        (
            "/src/app/.git/modules/lib",
            ProjectKind::Git,
            vec![row("/src/app/vendor/lib"), row("/src/lib-fix")],
            "/src/app/vendor/lib",
        ),
        // Git 2.56 lists the Git directory itself there, which shows the
        // key (#5810), as it does before the rows are read.
        (
            "/src/app/.git/modules/lib",
            ProjectKind::Git,
            vec![row("/src/app/.git/modules/lib"), row("/src/lib-fix")],
            "/src/app/.git/modules/lib",
        ),
        (
            "/src/app/.git/modules/lib",
            ProjectKind::Git,
            vec![],
            "/src/app/.git/modules/lib",
        ),
        // A bare repository lists itself first, and is its own folder.
        (
            "/src/mirror.git",
            ProjectKind::Git,
            vec![row("/src/mirror.git"), row("/src/mirror-fix")],
            "/src/mirror.git",
        ),
        ("/src/notes", ProjectKind::Folder, vec![], "/src/notes"),
    ] {
        assert_eq!(
            project(key, kind, rows).folder(),
            Path::new(folder),
            "{key}"
        );
    }
}

#[test]
fn primary_worktree_matches_repository_root_or_git_directory() {
    let project = |key: &str| {
        SidebarProject::new(
            project_id(1),
            RepositoryId(Uuid::from_u128(10)),
            "cagents".into(),
            key.into(),
            vec![],
            vec![],
        )
    };
    let root = Path::new("/repo/cagents");
    assert!(project("/repo/cagents").is_primary_worktree(root));
    let ordinary = project("/repo/cagents/.git");
    assert!(ordinary.is_primary_worktree(root));
    assert!(!ordinary.is_primary_worktree(Path::new("/repo/cagents-worktree")));
    assert!(!ordinary.is_relocated() && !ordinary.lacks_main_checkout());
    // A bare repository has no checkout of its own to be the primary one.
    let bare = project("/repo/mirror.git");
    assert!(bare.is_primary_worktree(Path::new("/repo/mirror.git")));
    assert!(!bare.is_primary_worktree(Path::new("/repo")));
    // A submodule's Git directory gives way to the checkout found for it.
    let key = Path::new("/repo/app/.git/modules/lib");
    let checkout = Path::new("/repo/app/lib");
    let mut submodule = project("/repo/app/.git/modules/lib");
    submodule.primary = Some(checkout.into());
    assert!(submodule.is_primary_worktree(checkout) && submodule.is_relocated());
    assert!(!submodule.is_primary_worktree(key));
    assert_eq!(submodule.folder(), checkout);
    submodule.primary = Some(key.into());
    assert!(submodule.lacks_main_checkout() && !submodule.is_relocated());

    // A pane saved at the Git directory is in the checkout found for it.
    submodule.primary = Some(checkout.into());
    submodule.worktrees = ["/repo/app/lib-fix", "/repo/app/lib"]
        .into_iter()
        .map(|path| SidebarWorktree::from_durable(WorktreeId::new(), path.into(), None))
        .collect();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![submodule]);
    let main = model.worktree_at(checkout).unwrap();
    assert_eq!(main.canonical_path, checkout);
    assert_eq!(model.worktree_at(key), Some(main));
}

/// The rail keeps the handle that folded the pane to it, at its own edge, so
/// the pane can be dragged open again.
#[test]
fn the_pane_and_its_rail_both_end_in_the_resize_handle() {
    use cosmic::iced::advanced::widget::Operation;
    struct Handle(Option<Rectangle>);
    impl Operation for Handle {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            bounds: Rectangle,
            _: &mut dyn cosmic::iced::advanced::widget::operation::Focusable,
        ) {
            if id == Some(&resize_handle_id()) {
                self.0 = Some(bounds);
            }
        }
    }
    let renderer = headless_renderer();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let state = SidebarState::default();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    for (mode, saved, width) in [
        (SidebarMode::Expanded, 200.0, 200.0),
        (SidebarMode::Expanded, 40.0, EXPANDED_WIDTH_MIN),
        (SidebarMode::Compact, 200.0, COMPACT_WIDTH),
    ] {
        let mut element = view_inner(
            &model,
            &state,
            mode,
            saved,
            false,
            &shortcuts,
            WindowCorner::default(),
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(1200.0, 700.0)),
        );
        let mut handle = Handle(None);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut handle);
        let handle = handle.0.expect("the edge has its handle");
        assert_eq!(handle.x + handle.width, width, "{mode:?}");
        assert_eq!(handle.height, 700.0, "{mode:?}: along the whole edge");
    }
}

#[test]
fn the_resize_handle_is_a_named_focusable_splitter() {
    use iced_accessibility::accesskit::{Action, Role};

    let handle: Element<'_, SidebarAction> =
        resize_handle(DEFAULT_EXPANDED_WIDTH, false, false).into();
    assert_eq!(
        handle.as_widget().id().map(|id| id.to_string()),
        Some(resize_handle_id().to_string()),
        "a mouse-only resize is an accessibility regression: the handle must be a focus target"
    );

    let tree = Tree::new(&handle);
    let bounds = Size::new(crate::splitter::WIDTH, 480.0);
    let node = layout::Node::with_children(bounds, vec![layout::Node::new(bounds)]);
    let accessible = handle.as_widget().a11y_nodes(
        Layout::new(&node),
        &tree,
        cosmic::iced::advanced::mouse::Cursor::Unavailable,
    );

    let root = accessible.root();
    assert_eq!(root.len(), 1);
    let node = root[0].node();
    assert_eq!(node.role(), Role::Splitter);
    assert_eq!(node.label(), Some(RESIZE_HANDLE_NAME));
    assert_eq!(
        node.numeric_value(),
        Some(f64::from(DEFAULT_EXPANDED_WIDTH))
    );
    assert_eq!(
        node.min_numeric_value(),
        Some(f64::from(EXPANDED_WIDTH_MIN))
    );
    assert_eq!(
        node.max_numeric_value(),
        Some(f64::from(EXPANDED_WIDTH_MAX))
    );
    assert_eq!(
        node.numeric_value_step(),
        Some(f64::from(crate::splitter::KEYBOARD_STEP))
    );
    for action in [Action::Focus, Action::Increment, Action::Decrement] {
        assert!(
            node.supports_action(action),
            "the handle must expose {action:?} to assistive technologies"
        );
    }
}

/// libcosmic labels a button from `name` alone; its visible text is not a
/// fallback, so an unnamed button reaches a screen reader as "button".
#[test]
fn every_pane_state_offers_its_action_under_an_accessible_name() {
    /// The accessible names of the button nodes only: the surrounding
    /// text contributes labels of its own, which are no substitute.
    fn button_labels(mut element: Element<'_, SidebarAction>) -> Vec<String> {
        let renderer = headless_renderer();
        let mut tree = Tree::new(element.as_widget());
        let root = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(240.0, 320.0)),
        );
        let accessible = element.as_widget().a11y_nodes(
            Layout::new(&root),
            &tree,
            cosmic::iced::advanced::mouse::Cursor::Unavailable,
        );
        accessible
            .root()
            .iter()
            .chain(accessible.children())
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect()
    }

    assert!(
        button_labels(error("disk on fire", false, false))
            .iter()
            .any(|label| label == "Choose a folder"),
        "the error state's button must carry its own accessible name"
    );

    for (query, filter, expected) in [
        (String::new(), SidebarFilter::All, "Open folder"),
        (String::new(), SidebarFilter::Attention, "Show all"),
        ("nothing".to_owned(), SidebarFilter::All, "Clear search"),
    ] {
        let mut state = SidebarState::default();
        state.apply(&SidebarAction::SearchChanged(query));
        state.apply(&SidebarAction::SetFilter(filter));
        let empty = empty(&state, false, false);
        assert!(
            button_labels(empty)
                .iter()
                .any(|label| label == expected || label.starts_with(&format!("{expected} · "))),
            "the empty state's action must be named {expected:?}"
        );
    }

    // The start page has the button, so the list beside it has only words.
    for compact in [false, true] {
        let beside = super::empty(&SidebarState::default().nav, compact, false, true, false);
        assert_eq!(button_labels(beside), Vec::<String>::new());
    }
}

#[test]
fn opening_entities_updates_only_the_selected_navigation_identity() {
    let project = project_id(1);
    let worktree = worktree(2, "main", false);
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::OpenRepository {
        project_id: project,
        repository: "/repo/cagents".into(),
    });
    assert_eq!(
        state.nav.selection,
        Some(SidebarSelection::Project(project))
    );

    state.apply(&SidebarAction::OpenWorktree {
        project_id: project,
        worktree_id: worktree.id,
        path: worktree.path.clone(),
    });
    assert_eq!(
        state.nav.selection,
        Some(SidebarSelection::Worktree {
            project_id: project,
            worktree_id: worktree.id,
        })
    );

    state.apply(&SidebarAction::OpenPullRequest {
        project_id: project,
        number: 42,
        url: Url::parse("https://github.com/example/cagents/pull/42").unwrap(),
    });
    assert_eq!(
        state.nav.selection,
        Some(SidebarSelection::PullRequest {
            project_id: project,
            number: 42,
        })
    );
}

#[test]
fn folder_git_status_prioritizes_mixed_descendants_in_either_order() {
    use ChangeArea::{Conflict, Staged, Unstaged, Untracked};
    use TreeGitStatus::{Conflicted, Modified};

    let entries = [
        ("mixed/new/file", Untracked, ChangeKind::Untracked),
        ("mixed/staged/new", Untracked, ChangeKind::Untracked),
        ("mixed/unstaged/new", Untracked, ChangeKind::Untracked),
        ("mixed/staged/file", Staged, ChangeKind::Added),
        ("mixed/unstaged/file", Unstaged, ChangeKind::Modified),
        ("mixed/nested/conflict/file", Conflict, ChangeKind::Unmerged),
    ];
    let mut snapshot = snapshot();
    snapshot.status.entries = entries
        .iter()
        .map(|&(path, area, kind)| {
            let mut entry = changed(repo_path(path), area, kind, None);
            if area == Conflict {
                entry.conflict = Some(ConflictKind::BothModified);
            }
            entry
        })
        .collect();
    snapshot.files.paths = entries
        .iter()
        .map(|(path, _, _)| repo_path(path))
        .chain([repo_path("mixed-clean/unchanged")])
        .collect();
    snapshot.files.paths.sort();

    for _ in 0..2 {
        let model = SourceControlModel::ready(main_key(), &snapshot);
        let statuses: Vec<_> = model
            .files
            .iter()
            .filter(|row| row.directory)
            .map(|row| (row.path.as_path(), row.git_status))
            .collect();
        assert_eq!(
            statuses,
            [
                (Path::new("mixed"), Some(Conflicted)),
                (Path::new("mixed/nested"), Some(Conflicted)),
                (Path::new("mixed/nested/conflict"), Some(Conflicted)),
                (Path::new("mixed/new"), Some(TreeGitStatus::Untracked)),
                (Path::new("mixed/staged"), Some(Modified)),
                (Path::new("mixed/unstaged"), Some(Modified)),
                (Path::new("mixed-clean"), None),
            ],
        );
        let files: Vec<_> = model
            .files
            .iter()
            .filter(|row| !row.directory)
            .map(|row| row.git_status)
            .collect();
        assert_eq!(
            files,
            [
                Some(Conflicted),
                Some(TreeGitStatus::Untracked),
                Some(TreeGitStatus::Added),
                Some(TreeGitStatus::Untracked),
                Some(Modified),
                Some(TreeGitStatus::Untracked),
                None,
            ],
        );
        snapshot.status.entries.reverse();
    }
}

#[test]
fn folder_git_status_counts_removed_paths_and_preserves_path_bytes() {
    let mut snapshot = snapshot();
    snapshot.status.entries = vec![
        changed(
            RepoPath::from_bytes(b"old\xff/deleted").unwrap(),
            ChangeArea::Staged,
            ChangeKind::Deleted,
            None,
        ),
        ChangedPath {
            old_path: Some(repo_path("rename-source/moved")),
            ..changed(
                repo_path("dest/moved"),
                ChangeArea::Staged,
                ChangeKind::Renamed,
                None,
            )
        },
        ChangedPath {
            old_path: Some(repo_path("copy-source/original")),
            ..changed(
                repo_path("dest/copied"),
                ChangeArea::Staged,
                ChangeKind::Copied,
                None,
            )
        },
    ];
    snapshot.files.paths = [
        b"copy-source/original".as_slice(),
        b"dest/copied",
        b"dest/moved",
        b"old\xfe/kept",
        b"old\xff/kept",
        b"rename-source/kept",
    ]
    .into_iter()
    .map(|path| RepoPath::from_bytes(path).unwrap())
    .collect();

    let model = SourceControlModel::ready(main_key(), &snapshot);
    let statuses: Vec<_> = model
        .files
        .iter()
        .filter(|row| row.directory)
        .map(|row| (row.path.as_bytes(), row.git_status))
        .collect();
    let modified = Some(TreeGitStatus::Modified);
    assert_eq!(
        statuses,
        [
            (b"copy-source".as_slice(), None),
            (b"dest", modified),
            (b"old\xfe", None),
            (b"old\xff", modified),
            (b"rename-source", modified),
        ],
    );
}

/// A folder says what it holds with a dot, but a conflict in it with the
/// letter a conflicted file has, which needs no color to be told apart.
#[test]
fn a_folder_with_a_conflict_has_its_letter() {
    let texts = |status| {
        drawn_texts(tree_git_mark(status, true), 100.0)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
    };
    assert_eq!(texts(TreeGitStatus::Conflicted), ["U"]);
    assert!(texts(TreeGitStatus::Modified).is_empty());
    assert!(texts(TreeGitStatus::Untracked).is_empty());
}

#[test]
fn a_file_changed_in_several_ways_shows_the_most_telling_one() {
    use ChangeArea::{Conflict, Staged, Unstaged, Untracked};
    let cases: [(&str, &[(ChangeArea, ChangeKind)], TreeGitStatus); 6] = [
        (
            "conflict",
            &[
                (Staged, ChangeKind::Added),
                (Conflict, ChangeKind::Unmerged),
            ],
            TreeGitStatus::Conflicted,
        ),
        (
            "copied",
            &[(Staged, ChangeKind::Copied)],
            TreeGitStatus::Copied,
        ),
        (
            "deleted",
            &[
                (Staged, ChangeKind::Modified),
                (Unstaged, ChangeKind::Deleted),
            ],
            TreeGitStatus::Deleted,
        ),
        // `git rm --cached` keeps the file.
        (
            "forgotten",
            &[
                (Staged, ChangeKind::Deleted),
                (Untracked, ChangeKind::Untracked),
            ],
            TreeGitStatus::Untracked,
        ),
        (
            "renamed",
            &[
                (Staged, ChangeKind::Renamed),
                (Unstaged, ChangeKind::Modified),
            ],
            TreeGitStatus::Renamed,
        ),
        (
            "typed",
            &[(Unstaged, ChangeKind::TypeChanged)],
            TreeGitStatus::TypeChanged,
        ),
    ];
    let mut snapshot = snapshot();
    snapshot.files.paths = cases.map(|(path, ..)| repo_path(path)).to_vec();
    snapshot.status.entries = cases
        .iter()
        .flat_map(|(path, changes, _)| {
            changes
                .iter()
                .map(|(area, kind)| changed(repo_path(path), *area, *kind, None))
        })
        .collect();
    for _ in 0..2 {
        let model = SourceControlModel::ready(main_key(), &snapshot);
        let statuses: Vec<_> = model.files.iter().map(|row| row.git_status).collect();
        assert_eq!(statuses, cases.map(|(.., status)| Some(status)));
        snapshot.status.entries.reverse();
    }

    // Forgotten and then ignored, the file is still there.
    let ignored = repo_path("deleted");
    snapshot.files.paths.retain(|path| *path != ignored);
    snapshot.files.ignored = vec![ignored.clone()];
    let model = SourceControlModel::ready(main_key(), &snapshot);
    let row = model.files.iter().find(|row| row.path == ignored).unwrap();
    assert_eq!((row.ignored, row.git_status), (true, None));
}

#[test]
fn the_files_tree_marks_untracked_files_a_collapsed_section_left_out() {
    let mut snapshot = snapshot();
    snapshot.status.entries = vec![
        changed(
            repo_path("src/new.rs"),
            ChangeArea::Staged,
            ChangeKind::Added,
            None,
        ),
        changed(
            repo_path("src/new.rs"),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        ),
    ];
    snapshot.status.untracked_omitted = true;
    snapshot.files.paths = ["docs/draft.md", "src/lib.rs", "src/new.rs"]
        .map(repo_path)
        .to_vec();
    snapshot.files.untracked = vec![0];
    let model = SourceControlModel::ready(main_key(), &snapshot);
    let rows: Vec<_> = model
        .files
        .iter()
        .map(|row| (&*row.chrome.accessible_name, row.git_status))
        .collect();
    assert_eq!(
        rows,
        [
            (
                "Folder docs, contains untracked files",
                Some(TreeGitStatus::Untracked)
            ),
            (
                "Open file docs/draft.md, untracked",
                Some(TreeGitStatus::Untracked)
            ),
            (
                "Folder src, contains changes",
                Some(TreeGitStatus::Modified)
            ),
            ("Open file src/lib.rs", None),
            ("Open file src/new.rs, added", Some(TreeGitStatus::Added)),
        ]
    );
}

#[test]
fn ignored_files_and_folders_are_muted_without_affecting_change_review() {
    let mut snapshot = snapshot();
    snapshot.files.ignored = vec![repo_path("build/nested/output.log"), repo_path("debug.log")];
    snapshot.files.ignored_directories = vec![repo_path("build"), repo_path("empty")];
    snapshot.files.paths.push(repo_path("build/tracked.rs"));
    snapshot.files.paths.sort();
    snapshot
        .files
        .ignored_directory_errors
        .insert(repo_path("empty"), "Folder is not readable".into());
    let original_changes = snapshot.status.entries.clone();
    let model = SourceControlModel::ready(source_control().key, &snapshot);
    assert_eq!(
        model.ignored_directory_errors,
        snapshot.files.ignored_directory_errors
    );
    for name in [
        "build",
        "build/nested",
        "build/nested/output.log",
        "debug.log",
        "empty",
    ] {
        assert!(
            model
                .files
                .iter()
                .find(|row| row.path == repo_path(name))
                .unwrap()
                .ignored,
            "{name}"
        );
    }
    assert!(
        !model
            .files
            .iter()
            .find(|row| row.path == repo_path("build/tracked.rs"))
            .unwrap()
            .ignored
    );
    assert!(
        !model
            .files
            .iter()
            .find(|row| row.path == repo_path("README.md"))
            .unwrap()
            .ignored
    );
    assert_eq!(
        model
            .groups
            .iter()
            .map(|group| group.rows.len())
            .sum::<usize>(),
        original_changes.len()
    );
}

#[test]
fn change_pages_reach_every_file_and_bulk_commands_cover_the_entire_group() {
    let paths: Vec<_> = (0..501)
        .map(|index| repo_path(&format!("file-{index:04}.rs")))
        .collect();
    let tree = file_rows(&paths);
    let mut visited = Vec::new();
    for page in 0..3 {
        let (rows, total) = change_row_page(&tree, None, true, page);
        assert_eq!(total, 501);
        assert!(rows.len() <= MAX_VISIBLE_CHANGE_ROWS);
        visited.extend(rows.into_iter().map(|row| row.path.clone()));
    }
    assert_eq!(visited, paths);
    let mut source = source_control();
    let group = ChangeGroup::new(
        source.key.worktree_id,
        ChangeArea::Unstaged,
        paths
            .iter()
            .map(|path| {
                ChangeRow::new(
                    source.key.worktree_id,
                    &changed(
                        path.clone(),
                        ChangeArea::Unstaged,
                        ChangeKind::Modified,
                        None,
                    ),
                )
            })
            .collect(),
    );
    source.groups = vec![group];
    let command = group_commands(&source, &source.groups[0], false)
        .into_iter()
        .find_map(|command| command.action)
        .unwrap();
    let command = resolve_group_command(&SidebarState::default(), &source, &command).unwrap();
    let SidebarAction::Stage { selection, .. } = command else {
        panic!("expected stage-all");
    };
    assert_eq!(selection.len(), 501);
    assert_eq!(selection.last().unwrap().path, paths[500]);
}

#[test]
fn partial_status_does_not_claim_untracked_files_are_clean() {
    let mut worktree =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let mut status = StatusSnapshot {
        untracked_omitted: true,
        ..StatusSnapshot::default()
    };
    worktree.apply_status(&status);
    assert!(worktree.chrome.tooltip.contains("no tracked changes"));
    status.dirty.unstaged = 1;
    worktree.apply_status(&status);
    assert_eq!(
        worktree.chrome.dirty_badge.as_deref(),
        Some("1 tracked change")
    );
    status.untracked_omitted = false;
    worktree.apply_status(&status);
    assert_eq!(worktree.chrome.dirty_badge.as_deref(), Some("1 change"));
    status.dirty.unstaged = 0;
    worktree.apply_status(&status);
    assert!(worktree.chrome.tooltip.contains("no changes"));
}

#[test]
fn worktree_change_badge_clears_after_clean_status_read() {
    let mut worktree =
        SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), Some("main".into()));
    let mut status = StatusSnapshot::default();
    status.dirty.unstaged = 1;
    worktree.apply_status(&status);
    assert!(worktree.chrome.dirty_badge.is_some());
    worktree.apply_status(&StatusSnapshot::default());
    assert!(worktree.chrome.dirty_badge.is_none());
    status.dirty.unstaged = 0;
    status.dirty.untracked = 1;
    worktree.apply_status(&status);
    assert!(worktree.chrome.dirty_badge.is_some());
    worktree.apply_status(&StatusSnapshot::default());
    assert!(worktree.chrome.dirty_badge.is_none());
}

#[test]
fn branch_only_changes_keep_historical_paths_and_accent() {
    let mut source = SourceControlModel::ready(
        main_key(),
        &RepositorySnapshot {
            status: StatusSnapshot::default(),
            files: WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: Vec::new(),
            remote_refs: Vec::new(),
            remote_heads: Vec::new(),
            operation: None,
            upstream_replaced: 0,
            upstream_others: None,
            created_base: None,
        },
    );
    assert!(!source.has_changes());
    let comparison = BranchComparison {
        base_ref: ref_name("refs/heads/trunk"),
        base_oid: oid_of(0x22),
        head: oid_of(0x11),
        merge_base: oid_of(0x22),
        entries: vec![
            crate::repository::DiffEntry {
                path: repo_path("deleted.txt"),
                old_path: None,
                kind: ChangeKind::Deleted,
                added_lines: Some(0),
                removed_lines: Some(4),
            },
            crate::repository::DiffEntry {
                path: repo_path("new name.txt"),
                old_path: Some(repo_path("old name.txt")),
                kind: ChangeKind::Renamed,
                added_lines: Some(0),
                removed_lines: Some(0),
            },
        ],
    };
    let branch = Arc::new(BranchChangesModel::new(comparison));
    assert_eq!(
        branch.rows[1].entry.old_path,
        Some(repo_path("old name.txt"))
    );
    assert!(
        branch
            .tree
            .iter()
            .any(|file| file.path == repo_path("deleted.txt"))
    );
    source.branch_changes = BranchChanges::Ready(branch);
    assert!(source.has_changes());
}

#[test]
fn a_folded_folder_stays_folded_as_its_neighbours_leave_and_return() {
    let rows =
        |paths: &[&str]| change_rows(&paths.iter().map(|path| repo_path(path)).collect::<Vec<_>>());
    let shown = |rows: &[FileRow], folded: &BTreeSet<RepoPath>| {
        visible_change_rows(rows, Some(folded), false)
            .0
            .iter()
            .map(|row| row.innermost.display().into_owned())
            .collect::<Vec<_>>()
    };
    let toggle = |row: &FileRow, folded: &mut BTreeSet<RepoPath>| {
        toggle_folded(folded, &row.path, &row.innermost);
    };
    let both = rows(&["crates/a/src/lib.rs", "crates/b/x.rs"]);
    let one = rows(&["crates/a/src/lib.rs"]);

    // The folder above both.
    let mut folded = BTreeSet::new();
    toggle(&both[0], &mut folded);
    assert_eq!(shown(&both, &folded), ["crates"]);
    assert_eq!(shown(&one, &folded), ["crates/a/src"]);

    // One of the two, which then shares the row above it, and the other way
    // around: what comes back beside it shows.
    let mut within = BTreeSet::new();
    toggle(&both[1], &mut within);
    let mut joined = BTreeSet::new();
    toggle(&one[0], &mut joined);
    for folded in [&within, &joined] {
        assert_eq!(shown(&one, folded), ["crates/a/src"]);
        assert_eq!(
            shown(&both, folded),
            ["crates", "crates/a/src", "crates/b", "crates/b/x.rs"]
        );
    }

    // Unfolding the shared row leaves none of its folders folded.
    folded.append(&mut within);
    toggle(&one[0], &mut folded);
    assert!(folded.is_empty(), "{folded:?}");
}

#[test]
fn change_folders_fold_independently_and_survive_view_restore() {
    let source = source_control();
    let mut state = SidebarState::default();
    let scope = ChangeTreeScope::Area(ChangeArea::Unstaged);
    let paths = |state: &SidebarState, scope, flat| {
        visible_change_rows(
            &source.files,
            state.worktree_view.collapsed_change_directories.get(&scope),
            flat,
        )
        .0
        .iter()
        .map(|row| row.path.display().into_owned())
        .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(&state, scope, false),
        ["src", "src/app.rs", "src/sidebar.rs", "README.md"]
    );
    state.apply(&SidebarAction::ToggleChangeDirectory {
        key: main_key(),
        scope,
        path: repo_path("src"),
        innermost: repo_path("src"),
    });
    assert_eq!(paths(&state, scope, false), ["src", "README.md"]);
    assert_eq!(
        paths(&state, ChangeTreeScope::Branch, false),
        ["src", "src/app.rs", "src/sidebar.rs", "README.md"]
    );
    assert_eq!(
        paths(&state, scope, true),
        ["src/app.rs", "src/sidebar.rs", "README.md"]
    );
    let saved = state.saved_view();
    let serialized = serde_json::to_string(&saved).unwrap();
    let mut restored = SidebarState::default();
    restored.restore_view(serde_json::from_str(&serialized).unwrap());
    assert_eq!(paths(&restored, scope, false), ["src", "README.md"]);
}

#[test]
fn file_pages_reach_later_siblings_without_mounting_the_entire_tree() {
    let paths = (0..450)
        .map(|i| repo_path(&format!("early/file-{i:03}.txt")))
        .chain(std::iter::once(repo_path("later/file.txt")))
        .collect::<Vec<_>>();
    let rows = file_rows(&paths);
    let expanded = BTreeSet::from([repo_path("early")]);
    let (first, total) = file_row_page(&rows, &expanded, "", false, false, 0);
    assert_eq!(first.len(), MAX_VISIBLE_FILE_ROWS);
    assert_eq!(total, 452);
    let (second, _) = file_row_page(&rows, &expanded, "", false, false, 1);
    assert_eq!(second.len(), 52);
    assert_eq!(second.last().unwrap().path, repo_path("later"));
    let (clamped, total) = file_row_page(&rows, &BTreeSet::new(), "", false, false, 1);
    assert_eq!(total, 2);
    assert_eq!(clamped.len(), 2);
    let top_level = file_rows(
        &(0..450)
            .map(|i| repo_path(&format!("file-{i:03}.txt")))
            .collect::<Vec<_>>(),
    );
    let (last, total) = file_row_page(&top_level, &BTreeSet::new(), "", false, false, 1);
    assert_eq!(total, 450);
    assert_eq!(last.len(), 50);
    assert_eq!(last.last().unwrap().path, repo_path("file-449.txt"));
}

#[test]
fn tree_starts_collapsed_and_flat_ignores_expansion() {
    let source = source_control();
    let mut state = SidebarState::default();
    let paths = |state: &SidebarState, flat, query: &str| {
        visible_file_rows(
            &source.files,
            &state.worktree_view.expanded_directories,
            query,
            flat,
            false,
        )
        .0
        .iter()
        .map(|row| row.path.display().into_owned())
        .collect::<Vec<_>>()
    };
    // A fresh tree shows only top-level rows; loading the whole project
    // tree stays cheap until the user opens folders.
    assert_eq!(paths(&state, false, ""), ["src", "README.md"]);
    state.apply(&SidebarAction::ToggleDirectory {
        key: main_key(),
        path: repo_path("src"),
    });
    assert_eq!(
        paths(&state, false, ""),
        ["src", "src/app.rs", "src/sidebar.rs", "README.md"]
    );
    // Flat mode and filters ignore expansion without losing tree state.
    assert_eq!(
        paths(&state, true, ""),
        ["src/app.rs", "src/sidebar.rs", "README.md"]
    );
    assert_eq!(paths(&state, true, "sidebar"), ["src/sidebar.rs"]);
    assert_eq!(
        paths(&state, false, ""),
        ["src", "src/app.rs", "src/sidebar.rs", "README.md"]
    );
    // Diff and change review always expand, independent of the file tree.
    let (expanded, _) = visible_file_rows(&source.files, &BTreeSet::new(), "", false, true);
    assert_eq!(
        expanded
            .iter()
            .map(|row| row.path.display().into_owned())
            .collect::<Vec<_>>(),
        ["src", "src/app.rs", "src/sidebar.rs", "README.md"]
    );
}

#[test]
fn expanded_folders_round_trip_through_display_paths() {
    let mut state = SidebarState::default();
    state.restore_expanded_display_paths(&[
        "src".into(),
        "src/nested".into(),
        "/absolute".into(),
        "..".into(),
        String::new(),
    ]);
    // Only relative, well-formed folders survive: the tree renders,
    // just collapsed, for anything the session could not name.
    assert_eq!(
        state.expanded_display_paths(),
        ["src".to_owned(), "src/nested".to_owned()]
    );
}

/// A headless `cosmic::Renderer`. `Widget::update` and `Widget::operate`
/// take one by reference; with no graphics device it falls back to
/// `tiny-skia`, which needs neither a device nor a surface.
pub fn headless_renderer() -> cosmic::Renderer {
    use cosmic::iced::advanced::renderer::Headless;
    use cosmic::iced::{Font, Pixels};

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("executor")
        .block_on(cosmic::Renderer::new(
            Font::default(),
            Pixels(14.0),
            Some("tiny-skia"),
        ))
        .expect("a headless renderer")
}

/// Everything a frame publishes when each of its focusable controls is
/// focused in turn and answered with a bare `Enter`.
///
/// This is the path a dialog leaves open. The overlay captures pointer and
/// touch, but the pane keeps whatever focus it held when the dialog opened
/// and libcosmic's modal popover declines to deliver a focus operation to
/// the content beneath it, so a focused control keeps answering the
/// keyboard. Focus by id exercises the same commands as keyboard traversal.
fn frame_enter_presses(
    renderer: &cosmic::Renderer,
    element: Element<'_, SidebarAction>,
) -> Vec<SidebarAction> {
    frame_enter_presses_at_width(renderer, element, 1280.0)
}

fn frame_enter_presses_at_width(
    renderer: &cosmic::Renderer,
    mut element: Element<'_, SidebarAction>,
    width: f32,
) -> Vec<SidebarAction> {
    use cosmic::iced::advanced::{Shell, clipboard, mouse, widget::operation};
    use cosmic::iced::{Event, Rectangle, keyboard};

    fn identities(tree: &Tree, into: &mut Vec<Id>) {
        into.extend(tree.id.clone());
        for child in &tree.children {
            identities(child, into);
        }
    }

    let mut tree = Tree::new(element.as_widget());
    let viewport = Rectangle::with_size(Size::new(width, 4_000.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let enter = Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Enter),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let mut identifiers = Vec::new();
    identities(&tree, &mut identifiers);
    let mut fired = Vec::new();
    for id in identifiers {
        let mut focus = operation::focusable::focus::<()>(id);
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut focus);
        let mut published = Vec::new();
        let mut shell = Shell::new(&mut published);
        element.as_widget_mut().update(
            &mut tree,
            &enter,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            renderer,
            &mut clipboard::Null,
            &mut shell,
            &viewport,
        );
        drop(shell);
        fired.extend(published);
    }
    fired
}

#[test]
fn the_panel_mounts_for_the_active_worktree_and_rebinds_rather_than_leaking_the_previous_one() {
    let model = panel_model();
    let mut state = SidebarState::default();

    assert!(
        bound_source_control(&model, &state).is_none(),
        "with nothing focused the panel must not mount: there is no worktree it could be \
             reading"
    );

    assert!(
        state.sync_active_worktree(&model, &focus_on(&main_key())),
        "focusing a known worktree must bind the panel to it"
    );
    assert_eq!(state.active_worktree(), Some(&main_key()));
    assert!(
        bound_source_control(&model, &state).is_some(),
        "the panel mounts once the bound worktree is the one the model holds"
    );

    // Focus moves to the sibling worktree. The model still holds `main`'s
    // rows, and those rows may not be shown under `fix-sidebar`'s name: a
    // press on one would stage a path in the wrong tree.
    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(state.active_worktree(), Some(&fix_key()));
    assert!(
        bound_source_control(&model, &state).is_none(),
        "a rebind must withhold the panel until the new worktree's own snapshot lands"
    );

    // A card that names no worktree - a browser, a pull-request list -
    // leaves the binding where it is rather than tearing the panel down.
    assert!(
        !state.sync_active_worktree(&model, &SidebarFocus::None),
        "focus that names no directory is not a rebind"
    );
    assert_eq!(state.active_worktree(), Some(&fix_key()));

    // A pane whose channel's worktree was removed runs in another checkout:
    // the panel unbinds rather than keep, or fall back to, any other.
    assert!(state.sync_active_worktree(&model, &SidebarFocus::Removed));
    assert_eq!(state.active_worktree(), None);
    assert!(bound_source_control(&model, &state).is_none());
    assert!(!state.sync_active_worktree(&model, &SidebarFocus::None));
    assert_eq!(
        state.active_worktree(),
        None,
        "focus naming nothing after it does not restore the worktree it left"
    );
    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));

    // A worktree the project list no longer holds cannot stay bound.
    let emptied = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    assert!(emptied.source_control.is_none());
    assert!(state.sync_active_worktree(&emptied, &SidebarFocus::None));
    assert_eq!(state.active_worktree(), None);
    assert!(bound_source_control(&emptied, &state).is_none());
}

#[test]
fn a_pinned_panel_worktree_binds_the_panel_without_moving_the_list() {
    let model = panel_model();
    let mut state = SidebarState::default();
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));
    let selected = state.nav.selection;
    let drawn = state.drawn_selection();

    state.pin_panel_worktree(Some(fix_key()));
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));
    assert_eq!(state.active_worktree(), Some(&fix_key()));
    // The list still draws, and acts on, what focus names.
    assert_eq!(state.nav.selection, selected);
    assert_eq!(state.drawn_selection(), drawn);
    assert_eq!(
        selected_project(&model, &state).map(|project| project.id),
        Some(main_key().project_id)
    );

    // Focus moving keeps the pinned panel; the list follows focus.
    assert!(!state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(
        state.drawn_selection(),
        Some(SidebarSelection::Worktree {
            project_id: fix_key().project_id,
            worktree_id: fix_key().worktree_id,
        })
    );

    // Unpinned, the panel follows focus again.
    state.pin_panel_worktree(None);
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));
    assert_eq!(state.active_worktree(), Some(&main_key()));

    // A pin to a worktree no project lists falls back to focus, not to
    // the worktree bound before.
    state.pin_panel_worktree(Some(ActiveWorktreeKey {
        canonical_path: PathBuf::from("/nowhere"),
        ..fix_key()
    }));
    assert!(!state.sync_active_worktree(&model, &focus_on(&main_key())));
    assert_eq!(state.active_worktree(), Some(&main_key()));
}

#[test]
fn separate_commit_fields_preserve_description_and_clear_together() {
    let mut state = SidebarState::default();
    let key = main_key();
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "Original subject\n\nDescription paragraph\nAnother line".into(),
    });
    assert_eq!(state.commit_draft.subject, "Original subject");
    let description = state.commit_draft.composer.0.text();
    assert!(description.starts_with("Description paragraph\nAnother line"));
    state.apply(&SidebarAction::CommitSubjectEditorAction {
        key: key.clone(),
        action: cosmic::iced::widget::text_editor::Action::SelectAll,
    });
    state.apply(&SidebarAction::CommitSubjectEditorAction {
        key: key.clone(),
        action: cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Paste(std::sync::Arc::new(
                "Revised subject".into(),
            )),
        ),
    });
    assert_eq!(state.commit_draft.composer.0.text(), description);
    assert_eq!(
        state.commit_message(),
        compose_commit_message("Revised subject", &description)
    );
    state.apply(&SidebarAction::CommitEditorAction {
        key,
        action: cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Paste(std::sync::Arc::new(
                "Added detail ".into(),
            )),
        ),
    });
    assert!(state.commit_message().starts_with("Revised subject\n\n"));
    assert!(state.commit_message().contains("Added detail "));
    state.clear_commit_message();
    assert!(state.commit_draft.subject.is_empty());
    assert!(state.commit_message().is_empty());
    assert!(state.commit_draft.composer.0.text().trim().is_empty());
    assert_eq!(compose_commit_message("Subject only", "\n"), "Subject only");
    state.apply(&SidebarAction::CommitSubjectEditorAction {
        key: main_key(),
        action: cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Paste(std::sync::Arc::new(
                "First line\nSecond line\nThird line".into(),
            )),
        ),
    });
    assert_eq!(
        state.commit_draft.subject,
        "First line Second line Third line"
    );
    assert!(
        !state
            .commit_draft
            .subject_composer
            .0
            .text()
            .trim_end_matches('\n')
            .contains('\n')
    );
    assert_eq!(state.commit_message(), "First line Second line Third line");
}

#[test]
fn source_control_selection_tracks_comparison_changes_for_the_same_file() {
    let mut state = SidebarState::default();
    let key = main_key();
    assert!(state.sync_active_worktree(&panel_model(), &focus_on(&key)));
    let path = repo_path("src/app.rs");
    let basis = DiffBasis::MergeBaseToHead {
        base_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
        head: Oid::parse_object("11".repeat(20)).unwrap(),
        merge_base: Oid::parse_object("22".repeat(20)).unwrap(),
    };

    state.select_file(&key, Some((path.as_path(), None)));
    state.select_file(&key, Some((path.as_path(), Some(&basis))));
    assert_eq!(
        state.worktree_view.panel_selection,
        Some(PanelSelection {
            path: path.clone(),
            basis: Some(basis)
        })
    );

    state.select_file(&key, Some((path.as_path(), Some(&DiffBasis::HeadToIndex))));
    assert_eq!(
        state.worktree_view.panel_selection,
        Some(PanelSelection {
            path: path.clone(),
            basis: Some(DiffBasis::HeadToIndex)
        })
    );
    state.select_file(&key, Some((path.as_path(), None)));
    assert_eq!(
        state.worktree_view.panel_selection,
        Some(PanelSelection { path, basis: None })
    );

    state.select_file(&key, None);
    assert_eq!(state.worktree_view.panel_selection, None);
}

#[test]
fn a_file_opened_in_another_worktree_leaves_the_panels_selection() {
    let mut state = SidebarState::default();
    assert!(state.sync_active_worktree(&panel_model(), &focus_on(&main_key())));
    let open = |key| SidebarAction::OpenChange {
        key,
        path: repo_path("src/app.rs"),
        area: ChangeArea::Unstaged,
    };
    state.apply(&open(fix_key()));
    assert_eq!(state.worktree_view.panel_selection, None);
    state.apply(&open(main_key()));
    assert_eq!(
        state.worktree_view.panel_selection,
        Some(PanelSelection {
            path: repo_path("src/app.rs"),
            basis: Some(DiffBasis::IndexToWorktree),
        })
    );
}

#[test]
fn rebinding_scopes_panel_drafts_and_restores_the_worktrees_commit_draft() {
    let model = panel_model();
    let mut state = SidebarState::default();
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));

    let key = main_key();
    state.apply(&SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "sidebar".into(),
    });
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "wip".into(),
    });
    state.apply(&SidebarAction::ToggleDirectory {
        key: key.clone(),
        path: repo_path("src"),
    });
    state.apply(&SidebarAction::RequestDiscard {
        key: key.clone(),
        request: DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: vec![PathSelection::from_changed_path(&changed(
                repo_path("src/app.rs"),
                ChangeArea::Unstaged,
                ChangeKind::Modified,
                None,
            ))],
            untracked: Vec::new(),
            confirmed: false,
        },
    });
    assert_eq!(state.files_query(), "sidebar");
    assert_eq!(state.commit_message(), "wip");
    assert!(state.pending_discard().is_some());

    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(
        state.files_query(),
        "",
        "a filter typed against one worktree's file tree cannot survive onto another's"
    );
    assert_eq!(
        state.commit_message(),
        "",
        "a commit message is written for the tree it will be committed to"
    );
    assert!(state.worktree_view.expanded_directories.is_empty());
    assert!(
        state.pending_discard().is_none(),
        "a confirmation counted against the worktree that was left must not be answerable"
    );
    state.apply(&SidebarAction::CommitMessageChanged {
        key: fix_key(),
        message: "Sibling subject\n\nSibling body".into(),
    });
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));
    assert_eq!(
        state.commit_message(),
        "wip",
        "returning to the owner restores its input"
    );
    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(state.commit_message(), "Sibling subject\n\nSibling body");
}

/// Going back to a worktree finds its panel as it was left, except for what
/// asked to act on it, and a deleted one leaves nothing behind.
#[test]
fn going_back_to_a_worktree_finds_its_panel_as_it_was_left() {
    let model = panel_model();
    let mut state = panel_state(&model);
    let key = main_key();
    for action in [
        SidebarAction::SetChangesTab {
            key: key.clone(),
            tab: ChangesTab::History,
        },
        SidebarAction::ToggleSection {
            key: key.clone(),
            section: PanelSection::Untracked,
        },
        SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: "sidebar".into(),
        },
        SidebarAction::ToggleDirectory {
            key: key.clone(),
            path: repo_path("src"),
        },
        SidebarAction::RequestAbortOperation {
            key: key.clone(),
            kind: OperationKind::Rebase,
            extra_changed_files: 0,
        },
    ] {
        state.apply(&action);
    }
    state.select_file(&key, Some((Path::new("src/app.rs"), None)));
    assert!(state.pending_git_confirmation().is_some());
    let left = state.worktree_view.clone();

    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(state.worktree_view, WorktreeView::default());
    assert!(state.sync_active_worktree(&model, &focus_on(&key)));
    assert_eq!(state.worktree_view, left);
    assert!(state.pending_git_confirmation().is_none());

    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    state.forget_worktree(&key.canonical_path);
    assert!(state.sync_active_worktree(&model, &focus_on(&key)));
    assert_eq!(state.worktree_view, WorktreeView::default());
}

#[test]
fn submitted_commit_clears_only_its_revision_even_while_parked() {
    let model = panel_model();
    let mut state = panel_state(&model);
    let key = main_key();
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "First subject\n\nFirst body".into(),
    });
    state.apply(&SidebarAction::AmendChanged {
        key: key.clone(),
        amend: true,
    });
    let submitted = state
        .submitted_commit_revision(&key, state.commit_message(), true)
        .unwrap();
    assert_eq!(
        state.submitted_commit_revision(&key, "Stale frame", true),
        None
    );
    state.sync_active_worktree(&model, &focus_on(&fix_key()));
    state.apply(&SidebarAction::CommitMessageChanged {
        key: fix_key(),
        message: "Other draft".into(),
    });
    state.clear_submitted_commit(&key, submitted);
    assert_eq!(state.commit_message(), "Other draft");
    state.sync_active_worktree(&model, &focus_on(&key));
    assert!(state.commit_message().is_empty());
    assert!(!state.commit_draft.amend);
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "New subject\n\nNew body".into(),
    });
    let next = state
        .submitted_commit_revision(&key, state.commit_message(), false)
        .unwrap();
    state.apply(&SidebarAction::CommitEditorAction {
        key: key.clone(),
        action: cosmic::iced::widget::text_editor::Action::Edit(
            cosmic::iced::widget::text_editor::Edit::Paste(Arc::new("Later edit ".into())),
        ),
    });
    let edited = state.commit_message().to_owned();
    state.sync_active_worktree(&model, &focus_on(&fix_key()));
    state.clear_submitted_commit(&key, next);
    state.sync_active_worktree(&model, &focus_on(&key));
    assert_eq!(
        state.commit_message(),
        edited,
        "later edits survive the older commit's completion"
    );
    // Even replacing text with the same text is a newer editing intent.
    state.apply(&SidebarAction::CommitMessageChanged {
        key: key.clone(),
        message: "New subject\n\nNew body".into(),
    });
    state.clear_submitted_commit(&key, next);
    assert_eq!(state.commit_message(), "New subject\n\nNew body");
}

#[test]
fn every_panel_section_expands_and_collapses() {
    let key = main_key();
    let mut state = SidebarState::default();

    for section in PanelSection::ALL {
        let before = state.section_expanded(section);
        state.apply(&SidebarAction::ToggleSection {
            key: key.clone(),
            section,
        });
        assert_eq!(
            state.section_expanded(section),
            !before,
            "{section:?} must answer its own toggle"
        );
        for other in PanelSection::ALL
            .into_iter()
            .filter(|other| *other != section)
        {
            assert_eq!(
                state.section_expanded(other),
                other.expanded_by_default(),
                "toggling {section:?} moved {other:?}"
            );
        }
        state.apply(&SidebarAction::ToggleSection {
            key: key.clone(),
            section,
        });
        assert_eq!(
            state.section_expanded(section),
            before,
            "{section:?} must return to where it was"
        );
    }
}

/// A path Git holds that Rust cannot decode.
///
/// Every mutation this panel raises names its paths by these bytes, so a
/// lossy label is the only thing a decode may ever produce. A `String`
/// anywhere on that route would either refuse the row or stage a different
/// file.
fn non_utf8_path() -> RepoPath {
    RepoPath::from_bytes(b"src/caf\xff.rs").expect("a repository path Git can hold")
}

#[test]
fn a_change_row_stages_unstages_and_discards_exactly_its_own_path() {
    let mut snapshot = snapshot();
    snapshot.status.entries = vec![
        changed(
            repo_path("src/app.rs"),
            ChangeArea::Staged,
            ChangeKind::Modified,
            Some((12, 3)),
        ),
        changed(
            non_utf8_path(),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        ),
        changed(
            repo_path("notes.txt"),
            ChangeArea::Untracked,
            ChangeKind::Untracked,
            None,
        ),
    ];
    let source = SourceControlModel::ready(main_key(), &snapshot);
    let key = main_key();

    let staged = source
        .group(ChangeArea::Staged)
        .expect("a staged group exists");
    let row = &staged.rows()[0];
    assert_eq!(
        row_commands(&source, ChangeArea::Staged, row, false)
            .into_iter()
            .map(|command| command.action)
            .collect::<Vec<_>>(),
        vec![Some(SidebarAction::Unstage {
            key: key.clone(),
            selection: vec![row.selection()],
        })],
        "a staged row offers unstage, and never a discard: there is nothing in the worktree \
             to throw away"
    );

    // The unstaged row's path cannot be decoded, and every command it
    // raises must still name it byte for byte.
    let unstaged = source
        .group(ChangeArea::Unstaged)
        .expect("an unstaged group exists");
    let row = &unstaged.rows()[0];
    assert_eq!(row.entry.path, non_utf8_path());
    let actions = row_commands(&source, ChangeArea::Unstaged, row, false)
        .into_iter()
        .map(|command| command.action)
        .collect::<Vec<_>>();
    assert_eq!(
        actions,
        vec![
            Some(SidebarAction::Stage {
                key: key.clone(),
                selection: vec![row.selection()],
            }),
            Some(SidebarAction::RequestDiscard {
                key: key.clone(),
                request: DiscardRequest {
                    worktree: key.canonical_path.clone(),
                    tracked: vec![row.selection()],
                    untracked: Vec::new(),
                    confirmed: false,
                },
            }),
        ]
    );

    // An untracked path exists nowhere but the worktree, so discarding it
    // deletes a file rather than restoring one from the index.
    let untracked = source
        .group(ChangeArea::Untracked)
        .expect("an untracked group exists");
    let row = &untracked.rows()[0];
    assert_eq!(
        row_commands(&source, ChangeArea::Untracked, row, false)
            .into_iter()
            .filter_map(|command| command.action)
            .find(|action| matches!(action, SidebarAction::RequestDiscard { .. })),
        Some(SidebarAction::RequestDiscard {
            key: key.clone(),
            request: DiscardRequest {
                worktree: key.canonical_path.clone(),
                tracked: Vec::new(),
                untracked: vec![repo_path("notes.txt")],
                confirmed: false,
            },
        })
    );

    // The group command acts on exactly the rows the group drew.
    assert_eq!(
        group_commands(&source, unstaged, false)
            .into_iter()
            .next()
            .and_then(|command| command.action)
            .and_then(|action| resolve_group_command(&SidebarState::default(), &source, &action)),
        Some(SidebarAction::Stage {
            key,
            selection: unstaged.visible_selection(),
        })
    );
}

#[test]
fn a_running_mutation_withholds_every_further_command_against_the_same_index() {
    let mut source = source_control();
    source.set_mutation(Some(MutationKind::Stage));
    let group = source
        .group(ChangeArea::Unstaged)
        .expect("an unstaged group exists");
    assert!(
        group_commands(&source, group, false)
            .iter()
            .all(|command| command.action.is_none())
            && row_commands(&source, ChangeArea::Unstaged, &group.rows()[0], false)
                .iter()
                .all(|command| command.action.is_none()),
        "two `git add` runs against one index corrupt each other's lock, so the second is not \
             enabled"
    );
}

#[test]
fn a_discard_is_raised_unconfirmed_and_only_the_dialog_can_confirm_it() {
    let source = source_control();
    let key = main_key();
    let group = source
        .group(ChangeArea::Unstaged)
        .expect("an unstaged group exists");
    let request = group_commands(&source, group, false)
        .into_iter()
        .filter_map(|command| command.action)
        .find_map(|action| {
            match resolve_group_command(&SidebarState::default(), &source, &action) {
                Some(SidebarAction::RequestDiscard { request, .. }) => Some(request),
                _ => None,
            }
        })
        .expect("the unstaged group offers a discard");
    assert!(
        !request.confirmed,
        "the surface may never build a confirmed discard: the service refuses an unconfirmed \
             one, and that refusal is the guard"
    );

    let mut state = SidebarState::default();
    state.apply(&SidebarAction::RequestDiscard {
        key: key.clone(),
        request: request.clone(),
    });
    let pending = state.pending_discard().expect("the dialog is now mounted");
    let SidebarAction::ConfirmDiscard {
        key: confirmed_key,
        request: confirmed,
    } = pending.confirm_action()
    else {
        panic!("the dialog's answer is the confirmed discard");
    };
    assert_eq!(confirmed_key, key);
    assert!(confirmed.confirmed);
    assert_eq!(
        (&confirmed.tracked, &confirmed.untracked),
        (&request.tracked, &request.untracked),
        "the confirmed request must name exactly the paths the dialog counted"
    );

    state.apply(&SidebarAction::CancelDiscard);
    assert!(state.pending_discard().is_none());
}

#[test]
fn a_discard_offers_undo_until_its_files_are_back() {
    use crate::repository::MutationOutcome;
    let key = main_key();
    let mut source = source_control();
    let mut state = SidebarState::default();
    let undo = |recovery: &str, names: &[&str]| SavedDiscard {
        recovery: recovery.into(),
        paths: names
            .iter()
            .map(|name| RepoPath::parse(name).unwrap())
            .collect(),
        conflict: false,
    };
    let offered = |state: &SidebarState, source: &SourceControlModel| {
        frame_enter_presses(
            &headless_renderer(),
            worktree_panel::source_control_notices(state, source, false, PanelScope::default())
                .into(),
        )
    };
    let said = |state: &SidebarState, source: &SourceControlModel| {
        laid_out_texts(
            worktree_panel::source_control_notices(state, source, false, PanelScope::default())
                .into(),
            Size::new(300.0, 200.0),
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
    };
    let undo_action = SidebarAction::UndoDiscard { key: key.clone() };
    assert!(!offered(&state, &source).contains(&undo_action));

    state.offer_discard_undo(&key, undo("first", &["src/a.rs"]));
    state.offer_discard_undo(&key, undo("second", &["b.rs", "c.rs"]));
    assert!(offered(&state, &source).contains(&undo_action));
    assert!(said(&state, &source).contains(&"Discarded 2 files.".to_owned()));

    // A command already running against the worktree holds it.
    source.set_mutation(Some(MutationKind::Stage));
    assert!(!offered(&state, &source).contains(&undo_action));
    source.set_mutation(None);

    // What an undo refused stays on offer, then the discard before it.
    state.settle_discard_undo(
        &key,
        "second",
        &Discarded {
            outcome: MutationOutcome::PartiallyApplied {
                paths: vec![RepoPath::parse("b.rs").unwrap()],
                failures: Vec::new(),
            },
            recovery: Some("second".into()),
            conflict: false,
        },
    );
    assert!(said(&state, &source).contains(&"Discarded c.rs.".to_owned()));
    // One whose copies are gone cannot block the one before it.
    state.settle_discard_undo(
        &key,
        "second",
        &Discarded::nothing_saved(MutationOutcome::Applied { paths: Vec::new() }),
    );
    assert!(said(&state, &source).contains(&"Discarded a.rs.".to_owned()));

    // One already gone, as a second press of the same key asks, takes no other
    // with it.
    let dismiss = |recovery: &str| SidebarAction::DismissDiscardUndo {
        key: key.clone(),
        recovery: recovery.into(),
    };
    state.apply(&dismiss("second"));
    assert!(state.discard_undo(&key).is_some());
    state.apply(&dismiss("first"));
    assert!(state.discard_undo(&key).is_none());

    // Nothing was discarded by keeping one side of a conflict.
    state.offer_discard_undo(
        &key,
        SavedDiscard {
            conflict: true,
            ..undo("third", &["d.rs"])
        },
    );
    assert!(offered(&state, &source).contains(&undo_action));
    assert!(said(&state, &source).contains(&"Resolved d.rs.".to_owned()));
    state.apply(&dismiss("third"));
    assert!(state.discard_undo(&key).is_none());
}

/// The offer outlives the window that made the discard, and where it can't be
/// made the panel says where the files are.
#[test]
fn a_new_window_offers_the_discards_kept_from_before_it() {
    let key = main_key();
    let source = source_control();
    let mut state = SidebarState::default();
    let saved = |recovery: &str, names: &[&str]| SavedDiscard {
        recovery: recovery.into(),
        paths: names
            .iter()
            .map(|name| RepoPath::parse(name).unwrap())
            .collect(),
        conflict: false,
    };
    let notices = |state: &SidebarState| -> Vec<String> {
        laid_out_texts(
            worktree_panel::source_control_notices(state, &source, false, PanelScope::default())
                .into(),
            Size::new(300.0, 400.0),
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect()
    };
    // One made in this window before the answer came is the latest.
    state.offer_discard_undo(&key, saved("3", &["now.rs"]));
    state.offer_kept_discards(
        &key,
        KeptDiscards {
            undoable: vec![
                saved("3", &["now.rs"]),
                saved("2", &["later.rs"]),
                saved("1", &["src/earlier.rs"]),
            ],
            stranded: vec![StrandedDiscard {
                saved: saved("0", &["notes.txt"]),
                folder: "/srv/.saved/discard-0".into(),
                copies: vec!["0".into()],
            }],
        },
    );
    for (recovery, said) in [
        ("3", "Discarded now.rs."),
        ("2", "Discarded later.rs."),
        ("1", "Discarded earlier.rs."),
    ] {
        assert_eq!(state.discard_undo(&key).unwrap().recovery, recovery);
        assert!(notices(&state).contains(&said.to_owned()));
        state.apply(&SidebarAction::DismissDiscardUndo {
            key: key.clone(),
            recovery: recovery.into(),
        });
    }
    assert!(state.discard_undo(&key).is_none());
    let stranded = notices(&state).concat();
    assert!(
        stranded.contains("Can’t undo discarding notes.txt here")
            && stranded.contains("/srv/.saved/discard-0/0"),
        "{stranded}"
    );
    state.apply(&SidebarAction::DismissDiscardUndo {
        key: key.clone(),
        recovery: "0".into(),
    });
    assert!(state.stranded_discard(&key).is_none());
    assert!(!notices(&state).concat().contains("notes.txt"));

    // A file that had been deleted has no copy, so the numbers can skip.
    let strand = |names: &[&str], copies: &[&str]| KeptDiscards {
        undoable: Vec::new(),
        stranded: vec![StrandedDiscard {
            saved: saved("4", names),
            folder: "/srv/.saved/discard-4".into(),
            copies: copies.iter().map(|&copy| copy.to_owned()).collect(),
        }],
    };
    state.offer_kept_discards(&key, strand(&["a.rs", "src/b.rs"], &["1", "3"]));
    let few = notices(&state).concat();
    assert!(
        few.contains("/srv/.saved/discard-4: 1 is a.rs, 3 is src/b.rs"),
        "{few}"
    );
    state.offer_kept_discards(
        &key,
        strand(&["a", "b", "c", "d", "e"], &["0", "1", "2", "3", "5"]),
    );
    let many = notices(&state).concat();
    assert!(
        many.contains("original-paths after the first two"),
        "{many}"
    );
}

#[test]
fn stashes_are_listed_this_branch_s_first_and_deleted_only_once_confirmed() {
    let key = main_key();
    let model = panel_model();
    let mut state = panel_state(&model);
    let mut without_conflict = snapshot();
    without_conflict.status.entries.pop();
    let mut source = SourceControlModel::ready(key.clone(), &without_conflict);
    let stash = |seed: u8, branch: &str, message: &str| Stash {
        oid: oid_of(seed),
        branch: Some(branch.into()),
        message: message.into(),
        unix_seconds: 0,
    };
    let (elsewhere, here) = (stash(1, "elsewhere", "theirs"), stash(2, "main", "ours"));
    fn body<'a>(
        model: &'a SidebarModel,
        state: &'a SidebarState,
        source: &'a SourceControlModel,
    ) -> Element<'a, SidebarAction> {
        git_inspector_panel_for(model, state, Some(source), PanelScope::Standalone, false).body
    }
    let texts = |state: &SidebarState, source: &SourceControlModel| {
        laid_out_texts(body(&model, state, source), Size::new(400.0, 4_000.0))
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
    };
    let presses = |state: &SidebarState, source: &SourceControlModel| {
        frame_enter_presses(&headless_renderer(), body(&model, state, source))
    };
    assert!(!texts(&state, &source).contains(&"Stashes".to_owned()));

    for stashes in [Some(vec![elsewhere.clone(), here.clone()]), None] {
        // The second read failed, which says nothing about what is there.
        state.apply(&SidebarAction::StashesRead {
            key: key.clone(),
            stashes,
        });
        let texts = texts(&state, &source);
        let at = |wanted: &str| texts.iter().position(|text| text == wanted).unwrap();
        assert!(at("Stashes") < at("ours") && at("ours") < at("theirs"));
        assert!(texts.iter().any(|text| text.starts_with("elsewhere · ")));
    }

    let restore = SidebarAction::RestoreStash {
        key: key.clone(),
        stash: here.oid.clone(),
    };
    let request = SidebarAction::RequestDropStash {
        key: key.clone(),
        stash: here.clone(),
    };
    let offered = presses(&state, &source);
    assert!(offered.contains(&restore) && offered.contains(&request));
    source.set_mutation(Some(MutationKind::Stage));
    let offered = presses(&state, &source);
    assert!(!offered.contains(&restore) && !offered.contains(&request));
    assert!(
        accessible_descriptions(&headless_renderer(), body(&model, &state, &source)).contains(&(
            "Restore ours".to_owned(),
            "Git operation in progress".to_owned()
        ))
    );

    let confirm = SidebarAction::ConfirmDropStash {
        key,
        stash: here.oid,
    };
    assert!(!state.accepts_confirmation(&confirm));
    state.apply(&request);
    assert!(state.accepts_confirmation(&confirm));
    state.apply(&confirm);
    assert!(!state.accepts_confirmation(&confirm));
}

#[test]
fn a_stash_is_named_after_its_files_and_never_made_over_conflicts() {
    let key = main_key();
    assert_eq!(
        source_control().stash_refusal().as_deref(),
        Some("Resolve the conflicts first")
    );
    let mut snapshot = snapshot();
    snapshot.status.entries.pop();
    let source = SourceControlModel::ready(key.clone(), &snapshot);
    assert_eq!(source.stash_refusal(), None);
    assert_eq!(source.stash_message().as_deref(), Some("app.rs and 2 more"));

    // One staged and changed again is one file.
    snapshot.status.entries.truncate(1);
    snapshot.status.entries.push(changed(
        repo_path("src/app.rs"),
        ChangeArea::Unstaged,
        ChangeKind::Modified,
        None,
    ));
    let source = SourceControlModel::ready(key.clone(), &snapshot);
    assert_eq!(source.stash_message().as_deref(), Some("app.rs"));

    snapshot.status.entries.clear();
    let source = SourceControlModel::ready(key, &snapshot);
    assert_eq!(source.stash_message(), None);
}

/// Git takes every new file into a stash, so one is offered only once they
/// are listed, and a greyed Stash says what stands in the way.
#[test]
fn a_stash_waits_until_its_new_files_are_shown() {
    let mut snapshot = snapshot();
    snapshot.status.entries.truncate(2);
    let shows = |snapshot: &RepositorySnapshot| {
        let (model, mut state) = operation_panel(snapshot);
        state.apply(&SidebarAction::StashesRead {
            key: main_key(),
            stashes: Some(Vec::new()),
        });
        let panel = || git_panel(&model, &state, 380.0, false);
        let offered = frame_enter_presses(&headless_renderer(), panel())
            .iter()
            .any(|action| matches!(action, SidebarAction::Stash { .. }));
        let reason = accessible_descriptions(&headless_renderer(), panel())
            .into_iter()
            .find_map(|(name, description)| (name == "Stash changes").then_some(description))
            .expect("Stash is in the header");
        (offered, reason)
    };
    assert_eq!(shows(&snapshot), (true, String::new()));

    snapshot.status.untracked_omitted = true;
    let folded = "Open Untracked to see which new files a stash would take.";
    assert_eq!(shows(&snapshot), (false, folded.to_owned()));

    snapshot.status.untracked_overflow = true;
    let many = "Too many untracked files to stash. Add their folder to .gitignore.";
    assert_eq!(shows(&snapshot), (false, many.to_owned()));

    // Opening Untracked wouldn't help during a merge.
    snapshot.operation = Some(merge_in_progress(None));
    let merging = "Finish or abort the merge first";
    assert_eq!(shows(&snapshot), (false, merging.to_owned()));
}

/// With Untracked folded nothing can be committed unstaged, which "Stage
/// changes to commit" alone wouldn't explain. Mid cherry-pick, opening it
/// would change nothing.
#[test]
fn a_greyed_commit_says_when_untracked_files_hold_it_back() {
    let mut snapshot = snapshot();
    snapshot.status.entries = vec![changed(
        repo_path("a.rs"),
        ChangeArea::Unstaged,
        ChangeKind::Modified,
        None,
    )];
    let described = |snapshot: &RepositorySnapshot, name: &str| {
        let (model, mut state) = operation_panel(snapshot);
        state.apply(&SidebarAction::CommitMessageChanged {
            key: main_key(),
            message: "Say something".into(),
        });
        accessible_descriptions(
            &headless_renderer(),
            git_panel(&model, &state, 380.0, false),
        )
        .into_iter()
        .find_map(|(label, description)| {
            // Its label's own text is described by nothing.
            (label == name && !description.is_empty()).then_some(description)
        })
        .expect("the commit button is shown")
    };
    assert!(described(&snapshot, "Commit 1 file").contains("Shortcut: "));

    snapshot.status.untracked_omitted = true;
    assert_eq!(
        described(&snapshot, "Commit"),
        "Stage changes, or open Untracked to commit every file"
    );

    // Too many to list are left out with Untracked open too.
    snapshot.status.untracked_overflow = true;
    assert_eq!(described(&snapshot, "Commit"), "Stage changes to commit");
    snapshot.status.untracked_overflow = false;

    let mut picking = merge_in_progress(None);
    picking.kind = OperationKind::CherryPick;
    picking.pending_commit = false;
    snapshot.operation = Some(picking);
    assert_eq!(described(&snapshot, "Commit"), "Stage changes to commit");
}

/// The fold is the window's, while each worktree is read on its own: one
/// read while Untracked was folded can't be called clean once it opens.
#[test]
fn a_worktree_read_without_its_new_files_is_not_called_clean() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    for (untracked_omitted, line) in [(true, "No tracked changes."), (false, "Nothing to commit.")]
    {
        snapshot.status.untracked_omitted = untracked_omitted;
        let (model, state) = operation_panel(&snapshot);
        assert!(state.section_expanded(PanelSection::Untracked));
        let texts = panel_texts(&model, &state);
        assert!(texts.iter().any(|text| text == line), "{texts:?}");
    }
}

#[test]
fn sidebar_worktree_and_tab_headers_share_the_same_separator_baseline() {
    use cosmic::iced::Point;
    let renderer = headless_renderer();
    let model = panel_model();
    let state = panel_state(&model);
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let width = 380.0;
    let tabs = widget::column::with_children(vec![
        crate::tab_strip::horizontal(
            widget::Id::new("header.geometry.tabs"),
            vec![],
            design::PRIMARY_CONTROL_SIZE,
            design::HEADER_HEIGHT,
        ),
        design::horizontal_rule(),
    ])
    .into();
    let surfaces = [
        view_inner(
            &model,
            &state,
            SidebarMode::Expanded,
            width,
            false,
            &shortcuts,
            WindowCorner::default(),
        ),
        file_panel(&model, &state, width, false),
        git_panel(&model, &state, width, false),
        tabs,
    ];
    fn first_rule(node: &layout::Node, parent: Point, width: f32) -> Option<f32> {
        let bounds = node.bounds();
        let origin = Point::new(parent.x + bounds.x, parent.y + bounds.y);
        let own = (node.children().is_empty()
            && (bounds.width - width).abs() < 0.1
            && (bounds.height - design::BORDER_WIDTH).abs() < 0.1)
            .then_some(origin.y);
        node.children()
            .iter()
            .filter_map(|child| first_rule(child, origin, width))
            .chain(own)
            .min_by(f32::total_cmp)
    }
    for mut surface in surfaces {
        let mut tree = Tree::new(&surface);
        let node = surface.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 300.0)),
        );
        assert_eq!(
            first_rule(&node, Point::ORIGIN, width),
            Some(design::HEADER_CONTENT_HEIGHT)
        );
    }
}

#[test]
fn the_git_tab_strip_offers_every_view_it_is_not_already_showing() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let published = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false));
        let offered: Vec<ChangesTab> = published
            .iter()
            .filter_map(|action| match action {
                SidebarAction::SetChangesTab { tab, .. } => Some(*tab),
                _ => None,
            })
            .collect();
        let expected: Vec<ChangesTab> = ChangesTab::ALL
            .into_iter()
            .filter(|it| *it != tab)
            .collect();
        assert_eq!(
            offered, expected,
            "the strip must offer the other two views and refuse the one already showing; \
                 from {tab:?} it published {offered:?}"
        );
    }
}

/// The standalone editor's sidebar has one row of navigation: the three
/// panels. It never also offers the Git views, which that host does not
/// load, and a view's option appears only on the view it arranges.
#[test]
fn the_standalone_sidebar_offers_one_level_of_navigation() {
    let renderer = headless_renderer();
    let model = panel_model();
    let state = panel_state(&model);
    for panel in WorktreePanel::ALL {
        let published = frame_enter_presses(
            &renderer,
            worktree_sidebar(&model, &state, 380.0, false, panel, true),
        );
        let offered: Vec<WorktreePanel> = published
            .iter()
            .filter_map(|action| match action {
                SidebarAction::SetWorktreePanel { panel } => Some(*panel),
                _ => None,
            })
            .collect();
        let expected: Vec<WorktreePanel> = WorktreePanel::ALL
            .into_iter()
            .filter(|it| *it != panel)
            .collect();
        assert_eq!(
            offered, expected,
            "from {panel:?} it published {published:?}"
        );
        assert!(
            !published
                .iter()
                .any(|action| matches!(action, SidebarAction::SetChangesTab { .. })),
            "a second row of Git views is a second level of navigation; {panel:?} \
                 published {published:?}"
        );
        assert_eq!(
            published
                .iter()
                .any(|action| matches!(action, SidebarAction::ToggleFilesFilter { .. })),
            panel == WorktreePanel::Files,
            "only Files offers the file filter; {panel:?} published {published:?}"
        );
        assert_eq!(
            published
                .iter()
                .any(|action| matches!(action, SidebarAction::SetChangeListMode { .. })),
            panel == WorktreePanel::Changes,
            "only a list of changed files offers tree/list; {panel:?} published \
                 {published:?}"
        );
    }
}

/// A Git view the standalone editor never loads cannot be left selected
/// behind its back: its Changes panel is the working tree, whatever the
/// shared state last recorded.
#[test]
fn the_standalone_changes_panel_is_always_the_working_tree() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let published = frame_enter_presses(
            &renderer,
            worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Changes, true),
        );
        assert!(
            published
                .iter()
                .any(|action| matches!(action, SidebarAction::Stage { .. })),
            "with {tab:?} recorded the panel must still draw the working tree; it \
                 published {published:?}"
        );
    }
}

/// A plain folder has only files, and one tab is not a choice. The host
/// says so up front, so the row never depends on whether the read has
/// landed yet, and a panel remembered from a Git tab falls back to Files.
#[test]
fn a_plain_folder_draws_no_panel_tabs() {
    let renderer = headless_renderer();
    let model = panel_model();
    let state = panel_state(&model);
    for panel in WorktreePanel::ALL {
        let published = frame_enter_presses(
            &renderer,
            worktree_sidebar(&model, &state, 380.0, false, panel, false),
        );
        assert!(
            !published
                .iter()
                .any(|action| matches!(action, SidebarAction::SetWorktreePanel { .. })),
            "{panel:?} published {published:?}"
        );
        assert!(
            published
                .iter()
                .any(|action| matches!(action, SidebarAction::ToggleFilesFilter { .. })),
            "{panel:?} must fall back to Files; it published {published:?}"
        );
    }
}

/// The tree/flat choice arranges changed files, so History, a list of
/// commits, does not offer it, nor does a branch not yet compared with its
/// base; and the one control names the arrangement it switches to.
#[test]
fn the_list_mode_toggle_follows_the_view_it_arranges() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let modes: Vec<FileListMode> =
            frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false))
                .into_iter()
                .filter_map(|action| match action {
                    SidebarAction::SetChangeListMode { mode, .. } => Some(mode),
                    _ => None,
                })
                .collect();
        // Changed files list flat until someone picks the tree.
        let expected = if tab == ChangesTab::Changes {
            vec![FileListMode::Tree]
        } else {
            Vec::new()
        };
        assert_eq!(modes, expected, "{tab:?}");
    }
    state.worktree_view.changes_tab = ChangesTab::Changes;
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    let names = accessible_names(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(names.iter().any(|name| name == "View as list"), "{names:?}");
    assert!(
        !names.iter().any(|name| name == "View as tree"),
        "{names:?}"
    );
}

/// Every tab is named in words; none is an unlabeled glyph.
#[test]
fn every_panel_tab_is_named() {
    let renderer = headless_renderer();
    let model = panel_model();
    let state = panel_state(&model);
    let names = accessible_names(&renderer, git_panel(&model, &state, 380.0, false));
    for tab in ChangesTab::ALL {
        assert!(
            names.iter().any(|name| name.starts_with(tab.description())),
            "{tab:?} is missing from {names:?}"
        );
    }
    // The count the tab draws is part of what it is called.
    assert!(
        names
            .iter()
            .any(|name| name == "Uncommitted changes in this worktree: 4"),
        "{names:?}"
    );
    let names = accessible_names(
        &renderer,
        worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, true),
    );
    for panel in WorktreePanel::ALL {
        assert!(
            names
                .iter()
                .any(|name| name.starts_with(panel.description(false))),
            "{panel:?} is missing from {names:?}"
        );
    }
    assert_eq!(
        WorktreePanel::Files.description(false),
        "Files in this worktree"
    );
    assert_eq!(
        WorktreePanel::Files.description(true),
        "Files in this folder"
    );
}

#[test]
fn unbound_panel_placeholder_names_projects_and_folders() {
    let model = SidebarModel::ready(SidebarMode::Expanded, Vec::new());
    let state = SidebarState::default();
    let texts: Vec<String> = laid_out_texts(
        file_panel(&model, &state, 380.0, false),
        Size::new(380.0, 400.0),
    )
    .into_iter()
    .map(|(text, _)| text)
    .collect();
    assert!(
        texts.iter().any(|text| text == "No project selected"),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Choose a folder or worktree in Projects, or open a folder."),
        "{texts:?}"
    );
    assert!(texts.iter().any(|text| text == "Open folder"), "{texts:?}");
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("No worktree selected") || text.contains("open a repository")),
        "{texts:?}"
    );
}

#[test]
fn tab_counts_stop_growing_past_three_digits() {
    assert_eq!(&*tab_count_label(7), "7");
    assert_eq!(&*tab_count_label(999), "999");
    assert_eq!(&*tab_count_label(1_000), "999+");
}

/// The Changes tab counts changed files, not group rows: a file with
/// both staged and unstaged edits is one change.
#[test]
fn the_changes_count_is_distinct_paths() {
    assert_eq!(source_control().change_count_label.as_deref(), Some("4"));
    let mut snapshot = snapshot();
    snapshot.status.entries.push(changed(
        repo_path("src/app.rs"),
        ChangeArea::Unstaged,
        ChangeKind::Modified,
        Some((1, 0)),
    ));
    let source = SourceControlModel::ready(main_key(), &snapshot);
    assert_eq!(source.change_count_label.as_deref(), Some("4"));
    let mut clean = self::snapshot();
    clean.status.entries.clear();
    assert_eq!(
        SourceControlModel::ready(main_key(), &clean).change_count_label,
        None
    );
}

/// Pushing is the branch's, in the header beside its name, so committed
/// work can be pushed from any view and without a commit subject.
#[test]
fn uploads_do_not_require_a_commit_subject_and_keep_their_guards() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    let pushes = |actions: &[SidebarAction]| {
        actions
            .iter()
            .any(|action| matches!(action, SidebarAction::Push { .. }))
    };
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        for width in [240.0, 380.0] {
            let actions = frame_enter_presses_at_width(
                &renderer,
                git_panel(&model, &state, width, false),
                width,
            );
            assert!(pushes(&actions), "{tab:?} at {width} offered no push");
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, SidebarAction::Commit { .. }))
            );
        }
    }
    for width in [240.0, 380.0] {
        let control = |source: &SourceControlModel, modal_open| {
            frame_enter_presses_at_width(
                &renderer,
                upload_control(source, modal_open, false).expect("a push or publish control"),
                width,
            )
        };
        let mut source = source_control();
        assert!(source.can_push());
        assert!(pushes(&control(&source, false)));
        assert!(!pushes(&control(&source, true)));
        source.set_mutation(Some(MutationKind::Stage));
        assert!(!pushes(&control(&source, false)));
        source.set_mutation(None);
        source.upstream = None;
        source.tracking = TrackingState::NoUpstream;
        assert!(source.can_publish());
        let actions = control(&source, false);
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, SidebarAction::OpenPublish { .. }))
        );
        assert!(!pushes(&actions));
    }
}

/// A branch with nothing to send draws no push control at all, rather than
/// one that can never be pressed.
#[test]
fn an_up_to_date_branch_offers_no_push() {
    let mut snapshot = snapshot();
    snapshot.status.tracking = TrackingState::Compared {
        upstream: "refs/remotes/origin/main".into(),
        ahead: 0,
        behind: 3,
    };
    let source = SourceControlModel::ready(main_key(), &snapshot);
    assert!(source.upstream.is_some());
    assert!(upload_control(&source, false, false).is_none());
}

/// A worktree opens on Branch when it has nothing uncommitted, since an
/// empty Changes view has nothing to show; it opens on Changes otherwise.
/// The pick is made once, from the worktree's first read, and never over
/// a view the user chose.
#[test]
fn a_clean_worktree_opens_on_its_branch_once() {
    let model = panel_model();
    let mut clean = snapshot();
    clean.status.entries.clear();
    let clean = SourceControlModel::ready(main_key(), &clean);
    let dirty = source_control();
    assert!(!clean.has_uncommitted_changes());
    assert!(dirty.has_uncommitted_changes());

    let mut state = panel_state(&model);
    // Nothing is picked before the read.
    state.settle_changes_tab(&SourceControlModel::loading(main_key()));
    assert_eq!(state.changes_tab(), ChangesTab::Changes);
    state.settle_changes_tab(&clean);
    assert_eq!(state.changes_tab(), ChangesTab::Branch);
    // A change arriving later does not move the view under the reader.
    state.settle_changes_tab(&dirty);
    assert_eq!(state.changes_tab(), ChangesTab::Branch);

    // Unless the view it opened on turns out to be empty: a new worktree's
    // branch has no commits when its agent makes the first edits.
    let compared = |paths: &[&str]| {
        let mut source = dirty.clone();
        source.branch_changes =
            BranchChanges::Ready(Arc::new(BranchChangesModel::new(BranchComparison {
                base_ref: ref_name("refs/heads/trunk"),
                base_oid: oid_of(0x22),
                head: oid_of(0x11),
                merge_base: oid_of(0x22),
                entries: paths
                    .iter()
                    .map(|path| crate::repository::DiffEntry {
                        path: repo_path(path),
                        old_path: None,
                        kind: ChangeKind::Modified,
                        added_lines: Some(1),
                        removed_lines: Some(0),
                    })
                    .collect(),
            })));
        source
    };
    state.leave_empty_branch(&compared(&["src/lib.rs"]));
    assert_eq!(state.changes_tab(), ChangesTab::Branch);
    state.leave_empty_branch(&compared(&[]));
    assert_eq!(state.changes_tab(), ChangesTab::Changes);

    // Another worktree picks again; a read of a worktree not bound picks
    // nothing.
    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert_eq!(state.changes_tab(), ChangesTab::Changes);
    state.settle_changes_tab(&clean);
    assert_eq!(state.changes_tab(), ChangesTab::Changes);
    let mut fix_clean = snapshot();
    fix_clean.status.entries.clear();
    state.settle_changes_tab(&SourceControlModel::ready(fix_key(), &fix_clean));
    assert_eq!(state.changes_tab(), ChangesTab::Branch);

    // The user's choice stands, and survives the window being restored.
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::SetChangesTab {
        key: main_key(),
        tab: ChangesTab::History,
    });
    state.settle_changes_tab(&clean);
    assert_eq!(state.changes_tab(), ChangesTab::History);
    let mut restored = panel_state(&model);
    restored.restore_view(state.saved_view());
    restored.settle_changes_tab(&clean);
    assert_eq!(restored.changes_tab(), ChangesTab::History);
    // A view restored for another worktree keeps nothing of this one's.
    let mut elsewhere = panel_state(&model);
    elsewhere.restore_view(state.saved_view().without_worktree_panel());
    elsewhere.settle_changes_tab(&clean);
    assert_eq!(elsewhere.changes_tab(), ChangesTab::Branch);
    // A view saved before the choice was recorded kept a tab other than
    // Changes only because it was chosen.
    let mut saved = state.saved_view();
    saved.changes_tab_chosen = false;
    let mut upgraded = panel_state(&model);
    upgraded.restore_view(saved);
    upgraded.settle_changes_tab(&clean);
    assert_eq!(upgraded.changes_tab(), ChangesTab::History);

    // A tab picked from a read is not kept: a worktree opened with changes
    // and committed since opens on Branch next time.
    let mut picked = panel_state(&model);
    picked.settle_changes_tab(&dirty);
    assert_eq!(picked.changes_tab(), ChangesTab::Changes);
    let mut next = panel_state(&model);
    next.restore_view(picked.saved_view());
    next.settle_changes_tab(&clean);
    assert_eq!(next.changes_tab(), ChangesTab::Branch);
}

/// With nothing to commit there is no commit box, and no tree/flat switch
/// over an empty list. A draft under way keeps its box.
#[test]
fn a_clean_worktree_draws_no_commit_box() {
    let renderer = headless_renderer();
    let mut model = panel_model();
    let mut clean = snapshot();
    clean.status.entries.clear();
    model.source_control = Some(SourceControlModel::ready(main_key(), &clean));
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;
    let names = accessible_names(&renderer, git_panel(&model, &state, 380.0, false));
    for absent in ["Commit subject", "Commit", "Amend"] {
        assert!(
            !names.iter().any(|name| name == absent),
            "{absent} drawn over a clean worktree: {names:?}"
        );
    }
    assert!(
        !names.iter().any(|name| name.starts_with("View as ")),
        "{names:?}"
    );
    // Committed work is still pushed from here.
    assert!(
        names
            .iter()
            .any(|name| name == "Push 2 commits to origin/main"),
        "{names:?}"
    );

    // The last commit can still be amended, which brings the box back.
    let actions =
        frame_enter_presses_at_width(&renderer, git_panel(&model, &state, 380.0, false), 380.0);
    let amend = SidebarAction::AmendChanged {
        key: main_key(),
        amend: true,
    };
    assert!(actions.contains(&amend), "{actions:?}");
    let mut amending = panel_state(&model);
    amending.worktree_view.changes_tab = ChangesTab::Changes;
    amending.apply(&amend);
    let names = accessible_names(&renderer, git_panel(&model, &amending, 380.0, false));
    assert!(
        names.iter().any(|name| name == "Commit subject"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "Amend last commit"),
        "{names:?}"
    );
    // Once the last commit is pushed, amending it would split the branch
    // from its upstream, so it isn't offered.
    let mut pushed = clean.clone();
    pushed.status.tracking = TrackingState::Compared {
        upstream: "refs/remotes/origin/main".into(),
        ahead: 0,
        behind: 0,
    };
    let mut pushed_model = panel_model();
    pushed_model.source_control = Some(SourceControlModel::ready(main_key(), &pushed));
    let names = accessible_names(&renderer, git_panel(&pushed_model, &state, 380.0, false));
    assert!(
        !names.iter().any(|name| name == "Amend last commit"),
        "{names:?}"
    );

    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "a draft".into(),
    });
    let names = accessible_names(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(
        names.iter().any(|name| name == "Commit subject"),
        "{names:?}"
    );
}

/// Until a message is begun, the box is the line it is written on. Amending
/// needs none, so it is offered apart.
#[test]
fn an_empty_commit_box_is_one_line() {
    let renderer = headless_renderer();
    let mut staged = snapshot();
    staged
        .status
        .entries
        .retain(|entry| entry.area == ChangeArea::Staged);
    let (model, mut state) = operation_panel(&staged);
    let shown = |state: &SidebarState| {
        let panel = git_inspector_panel(&model, state, false);
        let commands: Vec<_> = panel
            .commands
            .iter()
            .map(|command| command.label.to_string())
            .collect();
        let names = accessible_names(&renderer, panel.body);
        let has = |wanted: &str| names.iter().any(|name| name == wanted);
        (
            has("Commit subject"),
            has("Commit") || has("Amend"),
            commands.iter().any(|label| label == "Amend last commit"),
        )
    };
    assert_eq!(shown(&state), (true, false, true));
    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "Say something".into(),
    });
    assert_eq!(shown(&state), (true, true, false));
}

/// A Commit that can't be pressed says what it waits for.
#[test]
fn a_disabled_commit_says_why() {
    let renderer = headless_renderer();
    let described = |snapshot: &RepositorySnapshot, message: &str| {
        let (model, mut state) = operation_panel(snapshot);
        state.apply(&SidebarAction::CommitMessageChanged {
            key: main_key(),
            message: message.into(),
        });
        accessible_descriptions(&renderer, git_panel(&model, &state, 380.0, false))
            .into_iter()
            .find_map(|(name, description)| (name == "Commit").then_some(description))
            .expect("the panel offers Commit")
    };
    let conflicted = snapshot();
    let mut staged = snapshot();
    staged
        .status
        .entries
        .retain(|entry| entry.area == ChangeArea::Staged);
    let mut clean = snapshot();
    clean.status.entries.clear();

    // A description alone is a message begun.
    assert_eq!(
        described(&staged, "\nWhy it changed"),
        "Enter a commit subject"
    );
    assert_eq!(
        described(&conflicted, "Subject"),
        "Resolve conflicts to commit"
    );
    assert_eq!(described(&clean, "Subject"), "Stage changes to commit");
    // One that can be is named for what it does and described by its keys.
    let ready = described(&staged, "Subject");
    assert!(ready.starts_with("Shortcut: "), "{ready}");
}

/// Push and publish are the Git views' header controls; Files has no place
/// for the publish form, so its header draws neither.
#[test]
fn the_files_view_draws_no_push() {
    let renderer = headless_renderer();
    let model = panel_model();
    let state = panel_state(&model);
    let names = accessible_names(
        &renderer,
        worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, true),
    );
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Push ") || name.starts_with("Publish ")),
        "{names:?}"
    );
}

/// A branch that cannot be pushed for a reason the panel would not
/// otherwise show says why on its push control, which is drawn disabled in
/// the Git views' header; no paragraph above the rows answers a question
/// about pushing nobody asked.
#[test]
fn an_unpushable_branch_says_why_on_its_push_control() {
    let mut source = source_control();
    assert_eq!(source.unpushable_reason(), None);
    source.branch = None;
    assert!(
        source
            .unpushable_reason()
            .is_some_and(|reason| reason.contains("name"))
    );
    source.head_oid = None;
    assert_eq!(
        source.unpushable_reason(),
        Some("Couldn’t tell which branch is checked out.")
    );
    assert!(upload_control(&source, false, false).is_some());
    source.detached = true;
    assert_eq!(source.unpushable_reason(), None);
    assert!(upload_control(&source, false, false).is_none());

    let mut unnamed = source_control();
    unnamed.upstream = None;
    assert!(unnamed.upstream_reported());
    assert!(
        unnamed
            .unpushable_reason()
            .is_some_and(|reason| reason.contains("upstream"))
    );

    // Drawn: a disabled control whose description is the reason, and no
    // standing text in either view.
    let renderer = headless_renderer();
    let reason = unnamed.unpushable_reason().unwrap();
    let model = panel_model().with_source_control(Some(unnamed.clone()));
    let state = panel_state(&model);
    let described = accessible_descriptions(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(
        described
            .iter()
            .any(|(name, description)| name == "Can’t push" && description.contains(reason)),
        "{described:?}"
    );
    assert!(
        !frame_enter_presses_at_width(&renderer, git_panel(&model, &state, 380.0, false), 380.0)
            .iter()
            .any(|action| matches!(action, SidebarAction::Push { .. })),
    );
    for panel in [WorktreePanel::Files, WorktreePanel::Changes] {
        let names = accessible_names(
            &renderer,
            worktree_sidebar(&model, &state, 380.0, false, panel, true),
        );
        assert!(!names.iter().any(|name| name.contains(reason)), "{names:?}");
    }
    let files = accessible_names(
        &renderer,
        worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, true),
    );
    assert!(!files.iter().any(|name| name == "Can’t push"), "{files:?}");

    // With no remote there is nowhere to publish, and nothing to explain,
    // whether or not Git could name the branch.
    let mut local = source_control();
    local.upstream = None;
    local.tracking = TrackingState::NoUpstream;
    local.remotes.clear();
    assert!(upload_control(&local, false, false).is_none());
    assert_eq!(local.unpushable_reason(), None);
    local.branch = None;
    assert_eq!(local.unpushable_reason(), None);
    local.head_oid = None;
    assert_eq!(local.unpushable_reason(), None);
    assert!(upload_control(&local, false, false).is_none());
}

/// A new repository with no commits yet is a legitimate state, not a
/// failure: it has no push to explain, is not called detached, and its
/// panel says nothing about `HEAD`.
#[test]
fn an_unborn_branch_reads_as_a_new_repository() {
    // `git init`, then optionally `git remote add`: no ref exists yet, so
    // there is no branch ref, remote ref or remote head to read.
    for (branch, remote) in [
        (Some("main".to_owned()), false),
        (Some("main".to_owned()), true),
        (None, false),
        (None, true),
    ] {
        let mut fresh = snapshot();
        fresh.status.head = HeadState::Unborn {
            branch: branch.clone(),
        };
        fresh.status.tracking = TrackingState::NoUpstream;
        fresh.local_refs.clear();
        fresh.remote_refs.clear();
        fresh.remote_heads.clear();
        if !remote {
            fresh.remotes.clear();
        }
        let source = SourceControlModel::ready(main_key(), &fresh);
        assert!(source.unborn && !source.is_folder());
        assert_eq!(source.unpushable_reason(), None);
        assert!(upload_control(&source, false, false).is_none());
        let unbound = SidebarState::default();
        let title = source_control_header_parts(
            &unbound,
            &source,
            None,
            false,
            PanelView::Git(ChangesTab::Changes),
            false,
        )
        .title;
        assert_eq!(title, branch.as_deref().unwrap_or("main"));
        assert!(!title.contains("detached"));

        let renderer = headless_renderer();
        let model = panel_model().with_source_control(Some(source.clone()));
        let state = panel_state(&model);
        for panel in [WorktreePanel::Files, WorktreePanel::Changes] {
            let names = accessible_names(
                &renderer,
                worktree_sidebar(&model, &state, 380.0, false, panel, true),
            );
            assert!(
                !names.iter().any(|name| name.contains("HEAD")
                    || name.contains("branch is checked out")
                    || name == "Can’t push"),
                "{names:?}"
            );
        }
    }
    // A `HEAD` that could not be read is not called detached either.
    let mut unknown = snapshot();
    unknown.status.head = HeadState::Unknown;
    let source = SourceControlModel::ready(main_key(), &unknown);
    assert!(!source.chrome.subheading.contains("detached"));
}

/// A folder filter that stopped before reaching every folder says how far it
/// searched, rather than counting matches it never looked for or offering a
/// narrower filter, which reaches no further. Matches it did find beyond the
/// list are still counted, with a narrower filter as their remedy.
#[test]
fn a_stopped_folder_search_says_how_far_it_searched() {
    use crate::repository_widget::{RepositoryFile, SearchCoverage, SearchStop};
    let texts = |files: &[&str], hidden: usize, stopped: Option<SearchStop>, skipped_folders| {
        let source = SourceControlModel::directory_listing(
            main_key(),
            Arc::new(FolderListing {
                query: "note".into(),
                files: files
                    .iter()
                    .map(|path| RepositoryFile {
                        path: (*path).into(),
                        ..Default::default()
                    })
                    .collect(),
                hidden,
                coverage: SearchCoverage {
                    stopped,
                    skipped_folders,
                },
            }),
        );
        let model = panel_model().with_source_control(Some(source));
        let mut state = panel_state(&model);
        state.worktree_view.files_filter_open = true;
        state.worktree_view.files_query = "note".into();
        laid_out_texts(
            worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, false),
            Size::new(380.0, 4000.0),
        )
        .into_iter()
        .map(|(text, _)| text)
        .filter(|text| {
            text.contains("match") || text.contains("search") || text.contains("not shown")
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(
        texts(&[], 0, Some(SearchStop::Folders(500)), false),
        ["No files match this filter in the first 500 folders."]
    );
    assert_eq!(
        texts(&["docs/note.md"], 0, Some(SearchStop::Folders(500)), false),
        ["Only the first 500 folders were searched. Files beyond them may also match."]
    );
    assert_eq!(
        texts(
            &["docs/note.md"],
            3,
            Some(SearchStop::Entries(50_000)),
            false
        ),
        [
            "Only the first 50,000 files and folders were searched. Files beyond them may also match.",
            "3 more files not shown — narrow the filter.",
        ]
    );
    assert_eq!(
        texts(&["docs/note.md"], 1, None, false),
        ["1 more file not shown — narrow the filter."]
    );
    assert_eq!(texts(&[], 0, None, false), ["No files match this filter."]);
    assert_eq!(
        texts(&[], 0, None, true),
        ["No files match this filter in the folders searched. Some folders could not be searched."]
    );
    assert_eq!(
        texts(&["docs/note.md"], 0, Some(SearchStop::Folders(500)), true),
        ["Some folders could not be searched. The search was limited to the first 500 folders."]
    );
}

#[test]
fn a_folder_search_does_not_report_no_matches_while_waiting_for_its_results() {
    let previous = RepoPath::parse(Path::new("other.txt")).unwrap();
    let mut source = SourceControlModel::directory(main_key(), &[previous]);
    source.set_reloading(true);
    let model = panel_model().with_source_control(Some(source));
    let mut state = panel_state(&model);
    state.worktree_view.files_filter_open = true;
    state.worktree_view.files_query = "note".into();
    let texts = laid_out_texts(
        worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, false),
        Size::new(380.0, 4000.0),
    );
    assert!(
        texts
            .iter()
            .all(|(text, _)| !text.starts_with("No files match"))
    );
}

/// A folder project's listing has no checkout behind it, so it has no
/// branch whose `HEAD` could have failed to read, and its header shows a
/// folder by its own name and path, from its first frame to a failed read.
#[test]
fn a_folder_has_no_git_chrome() {
    let folder = SourceControlModel::directory_listing(
        source_control().key,
        Arc::new(FolderListing {
            files: vec![crate::repository_widget::RepositoryFile {
                path: "notes.md".into(),
                ..Default::default()
            }],
            ..FolderListing::default()
        }),
    );
    assert!(folder.is_folder());
    assert_eq!(folder.unpushable_reason(), None);
    assert!(upload_control(&folder, false, false).is_none());

    // A worktree row an application keeps for the folder says nothing
    // true of it; the folder's header takes its own name and path instead.
    let row = panel_worktree(&main_key(), "feature");
    let state = SidebarState::default();
    let header = |source: &SourceControlModel| {
        let parts =
            source_control_header_parts(&state, source, Some(&row), false, PanelView::Files, false);
        (
            parts.title.to_owned(),
            parts.tooltip.to_owned(),
            parts.activity,
        )
    };
    let path = main_key().canonical_path.display().to_string();
    let (title, tooltip, _) = header(&folder);
    assert_eq!(title, "main");
    assert_eq!(tooltip, path);
    assert!(!tooltip.contains("Branch"));
    // The same row heads a Git worktree's panel.
    assert_eq!(header(&source_control()).0, "feature");

    let titled = folder.clone().with_folder_title("Untitled notes");
    assert_eq!(header(&titled).0, "Untitled notes");
    // A Git worktree keeps its branch.
    assert_eq!(
        source_control()
            .with_folder_title("Untitled notes")
            .chrome
            .subheading
            .as_ref(),
        "main"
    );

    let loading = SourceControlModel::loading_folder(main_key());
    assert!(loading.is_folder());
    assert_eq!(header(&loading).2, Some("Loading folder…"));

    let renderer = headless_renderer();
    let mut failed = SourceControlModel::loading_folder(main_key());
    failed.read_failed("Permission denied");
    let model = panel_model().with_source_control(Some(failed));
    let state = panel_state(&model);
    let names = accessible_names(
        &renderer,
        worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Files, false),
    );
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Couldn’t read this folder.")),
        "{names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|name| name.starts_with("Couldn’t read this worktree")),
        "{names:?}"
    );
}

/// One read that fails, as when a device drops for a moment, says so above the
/// rows an earlier one left.
#[test]
fn a_failed_refresh_keeps_the_rows_and_says_so() {
    let renderer = headless_renderer();
    let names = |source: &SourceControlModel| {
        let model = panel_model().with_source_control(Some(source.clone()));
        let state = panel_state(&model);
        accessible_names(
            &renderer,
            worktree_sidebar(&model, &state, 380.0, false, WorktreePanel::Changes, false),
        )
    };
    let mut source = source_control();
    let read = names(&source);
    source.set_reloading(true);
    source.read_failed("The device is unreachable");
    assert!(!source.is_reloading());
    assert_eq!(source.failure(), Some("The device is unreachable"));

    let failed = names(&source);
    let at = failed
        .iter()
        .position(|name| name.starts_with("Couldn’t refresh this worktree"))
        .unwrap_or_else(|| panic!("{failed:?}"));
    assert_eq!(failed[at + 1], "Try again");
    // The button's label is a node of its own, among the rows' labels.
    let mut rest = failed;
    rest.remove(at);
    rest.retain(|name| name != "Try again");
    assert_eq!(rest, read, "the rows stay");

    source.read_unchanged(None);
    assert_eq!(source.failure(), None);
    assert_eq!(names(&source), read);
}

/// A folder project's filter is answered by reading the folder again, so
/// that read says it is searching rather than refreshing.
#[test]
fn a_folder_filter_read_says_it_is_searching() {
    let mut folder = SourceControlModel::directory_listing(source_control().key, Arc::default());
    folder.set_reloading(true);
    let mut state = SidebarState::default();
    let activity = |state: &SidebarState, folder: &SourceControlModel| {
        source_control_header_parts(state, folder, None, false, PanelView::Files, true).activity
    };
    assert_eq!(activity(&state, &folder), Some("Refreshing…"));
    state.apply(&SidebarAction::FilesQueryChanged {
        key: folder.key.clone(),
        query: "todo".into(),
    });
    assert_eq!(activity(&state, &folder), Some("Searching files…"));
    folder.set_reloading(false);
    assert_eq!(activity(&state, &folder), None);
}

/// Committing belongs to the working tree, and the working tree is one of
/// three views. Leaving the commit box under History or branch review
/// would offer a mutation of state that view is not showing.
#[test]
fn committing_is_offered_only_by_the_working_tree_view() {
    let renderer = headless_renderer();
    // Git refuses a commit while any path is unmerged, so the fixture's
    // conflict would hide Commit from every view.
    let mut resolved = snapshot();
    resolved
        .status
        .entries
        .retain(|entry| entry.area != ChangeArea::Conflict);
    resolved.status.dirty.conflicted = 0;
    let model =
        panel_model().with_source_control(Some(SourceControlModel::ready(main_key(), &resolved)));
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "a message".into(),
    });
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let commits = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false))
            .iter()
            .any(|action| matches!(action, SidebarAction::Commit { .. }));
        assert_eq!(
            commits,
            tab == ChangesTab::Changes,
            "{tab:?} offered Commit: {commits}"
        );
    }
}

/// Someone who has never staged anything can still commit: with nothing
/// staged the button takes every listed file, and once something is staged,
/// that choice.
#[test]
fn commit_takes_everything_while_nothing_is_staged() {
    let renderer = headless_renderer();
    let presses = |snapshot: &RepositorySnapshot| {
        let model = panel_model()
            .with_source_control(Some(SourceControlModel::ready(main_key(), snapshot)));
        let mut state = panel_state(&model);
        state.worktree_view.changes_tab = ChangesTab::Changes;
        state.apply(&SidebarAction::CommitMessageChanged {
            key: main_key(),
            message: "a message".into(),
        });
        frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false))
            .into_iter()
            .filter(|action| {
                matches!(
                    action,
                    SidebarAction::Commit { .. } | SidebarAction::CommitAll { .. }
                )
            })
            .collect::<Vec<_>>()
    };
    let mut changed = snapshot();
    changed
        .status
        .entries
        .retain(|entry| entry.area != ChangeArea::Conflict);
    changed.status.dirty.conflicted = 0;
    assert!(
        presses(&changed)
            .iter()
            .all(|action| matches!(action, SidebarAction::Commit { .. }))
    );

    changed
        .status
        .entries
        .retain(|entry| entry.area != ChangeArea::Staged);
    changed.status.dirty.staged = 0;
    let all = presses(&changed);
    assert!(!all.is_empty());
    assert!(
        all.iter()
            .all(|action| matches!(action, SidebarAction::CommitAll { message, .. } if message == "a message"))
    );
    let source = SourceControlModel::ready(main_key(), &changed);
    assert_eq!(
        source.commit_all_selection().len(),
        changed.status.entries.len()
    );

    // A repository inside this one is left to be staged by hand.
    let mut nested = changed.clone();
    for entry in &mut nested.status.entries {
        entry.submodule = true;
    }
    assert!(presses(&nested).is_empty());
    nested.status.entries[0].submodule = false;
    let source = SourceControlModel::ready(main_key(), &nested);
    assert_eq!(source.commit_all_extent(), (1, true));

    // A file staged a moment ago, before the list was read again.
    let mut source = SourceControlModel::ready(main_key(), &changed);
    source
        .settled_clicks
        .extend(false, [changed.status.entries[0].path.clone()]);
    assert!(!source.commits_all());

    // Files that weren't read can't be promised.
    changed.status.untracked_omitted = true;
    assert!(presses(&changed).is_empty());
}

/// Every change group discloses the same way. `Unstaged` used to be the
/// one group with no way to fold a long list away.
#[test]
fn every_change_group_folds_away_its_rows() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;
    for section in PanelSection::ALL {
        assert!(
            state.section_expanded(section),
            "the fixture opens every group; {section:?} was closed"
        );
    }
    let unstaged_row = |action: &SidebarAction| {
        matches!(
            action,
            SidebarAction::OpenChange {
                area: ChangeArea::Unstaged,
                ..
            }
        )
    };
    let open = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(
        open.iter().any(unstaged_row),
        "the fixture must draw unstaged rows for this test to mean anything; it published \
             {open:?}"
    );
    state.apply(&SidebarAction::ToggleSection {
        key: main_key(),
        section: PanelSection::Unstaged,
    });
    assert!(!state.section_expanded(PanelSection::Unstaged));
    let folded = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(
        !folded.iter().any(unstaged_row),
        "a folded group must draw none of its rows; it published {folded:?}"
    );
    assert!(
        folded.iter().any(|action| matches!(
            action,
            SidebarAction::ToggleSection {
                section: PanelSection::Unstaged,
                ..
            }
        )),
        "the folded group must keep the control that reopens it; it published {folded:?}"
    );
}

#[test]
fn no_panel_command_is_pressable_while_a_dialog_is_open() {
    let renderer = headless_renderer();
    let mut model = panel_model();
    for project in &mut model.projects {
        project.github_ready = true;
    }
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;

    // The Changes view contains index mutations; History and Branch are
    // separate views with their own commands, and each must stand down.
    let live = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, false));
    assert!(
        live.iter()
            .any(|action| matches!(action, SidebarAction::Stage { .. })),
        "the fixture must actually draw the commands this test is about; it published {live:?}"
    );

    let gated = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, true));
    assert!(
        gated.is_empty(),
        "a dialog is an overlay: the pane keeps the focus it held when the dialog opened and \
             answers Enter behind it, and the application refuses every pane action while a modal \
             is up - so a control that still published one would report itself enabled, take the \
             press, and do nothing. It published {gated:?}"
    );
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let gated = frame_enter_presses(&renderer, git_panel(&model, &state, 380.0, true));
        assert!(
            gated.is_empty(),
            "{tab:?} published {gated:?} behind a modal"
        );
    }
}

#[test]
fn the_discard_confirmations_own_answers_survive_the_modal_it_is_itself() {
    let renderer = headless_renderer();
    let key = main_key();
    let pending = DiscardConfirmation {
        key: key.clone(),
        request: DiscardRequest {
            worktree: key.canonical_path.clone(),
            tracked: Vec::new(),
            untracked: vec![repo_path("notes.txt")],
            confirmed: false,
        },
    };
    let fired = frame_enter_presses(
        &renderer,
        discard_confirmation_dialog(&pending, Id::new("dialog.question.DiscardChanges")),
    );
    assert!(
        fired.contains(&SidebarAction::CancelDiscard),
        "refusing the dialog's own Cancel while the dialog is up would strand it with no way \
             out; it published {fired:?}"
    );
    assert!(
        fired.contains(&pending.confirm_action()),
        "the dialog's Discard is the only route to a confirmed request; it published {fired:?}"
    );
}

#[test]
fn background_activity_keeps_panel_content_in_place() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = headless_renderer();
    let bounds = |mut element: Element<'_, SidebarAction>, width| {
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 700.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| {
                let label = node.node().label()?;
                let rect = node.node().bounds()?;
                Some((label.to_owned(), [rect.x0, rect.y0, rect.x1, rect.y1]))
            })
            .collect::<BTreeMap<_, _>>()
    };
    for width in [220.0, 380.0] {
        for panel in [WorktreePanel::Files, WorktreePanel::Changes] {
            let model = panel_model();
            let state = panel_state(&model);
            let before = bounds(
                worktree_sidebar(&model, &state, width, false, panel, true),
                width,
            );
            assert!(before.len() > 3, "fixture must contain visible controls");
            for mutation in [None, Some(MutationKind::Stage)] {
                let mut busy = model.clone();
                let source = busy.source_control.as_mut().unwrap();
                source.reloading = true;
                source.mutation = mutation;
                let after = bounds(
                    worktree_sidebar(&busy, &state, width, false, panel, true),
                    width,
                );
                for (label, rect) in &before {
                    assert_eq!(after.get(label), Some(rect), "{panel:?}: {label} moved");
                }
            }
        }
    }
}

#[test]
fn loading_more_history_keeps_commits_and_pager_in_place() {
    let mut source = source_control();
    let identity = CommitIdentity {
        name: "Author".into(),
        email: "author@example.com".into(),
        timestamp: 0,
        offset_minutes: 0,
    };
    source.history = vec![CommitRow::new(
        &CommitSummary {
            oid: oid_of(1),
            parents: vec![],
            author: identity.clone(),
            committer: identity,
            subject: "Existing commit".into(),
            body: String::new(),
        },
        &crate::ui_controls::Calendar::now(),
    )];
    source.history_loaded = true;
    assert_eq!(history_notice(&source), None);
    let renderer = headless_renderer();
    let state = SidebarState::default();
    let before = accessible_names(&renderer, history_section(&state, &source, false));
    assert!(
        before
            .iter()
            .any(|name| name.contains(&format!("Load {HISTORY_PAGE_SIZE} more commits")))
    );
    source.mark_history_requested();
    assert_eq!(history_notice(&source), None);
    let after = accessible_names(&renderer, history_section(&state, &source, false));
    assert_eq!(before, after);
    assert!(
        frame_enter_presses(&renderer, history_section(&state, &source, false))
            .iter()
            .all(|action| !matches!(action, SidebarAction::LoadMoreHistory { .. }))
    );
}

#[test]
fn a_commits_menu_copies_it_and_starts_a_worktree_there() {
    let run = |command| SidebarAction::CommitCommand {
        key: main_key(),
        oid: oid_of(1),
        command,
    };
    let entries: Vec<_> = worktree_panel::commit_menu(&main_key(), &oid_of(1))
        .into_iter()
        .flatten()
        .map(|(label, _, action, _)| (label, action.expect("every entry can be used")))
        .collect();
    let open = SidebarAction::OpenCommit {
        key: main_key(),
        oid: oid_of(1),
    };
    assert_eq!(
        entries,
        [
            ("Open".to_owned(), open),
            ("Copy commit ID".to_owned(), run(CommitCommand::CopyId)),
            ("Copy message".to_owned(), run(CommitCommand::CopyMessage)),
            (
                "New worktree from here…".to_owned(),
                run(CommitCommand::NewWorktree)
            ),
        ]
    );
}

#[test]
fn a_history_page_is_asked_for_once_and_a_short_page_ends_the_walk() {
    let mut source = source_control();
    assert!(
        source.wants_history(),
        "a worktree whose HEAD names a commit has a walk worth offering"
    );
    assert!(!source.history_requested());
    source.mark_history_requested();
    assert!(
        source.history_requested(),
        "expanding History twice must not queue a second walk"
    );

    assert_eq!(source.history_count(), None, "nobody has asked yet");
    source.append_history(&[]);
    assert_eq!(
        source.history_count(),
        Some(0),
        "an empty page is an answer; \"nobody asked\" is not"
    );
    assert!(!source.can_load_history(), "a short page ends the walk");
}
#[test]
fn untracked_starts_expanded_and_history_reloads_when_head_moves() {
    assert!(SidebarState::default().section_expanded(PanelSection::Untracked));
    let mut previous = SourceControlModel::ready(main_key(), &snapshot());
    previous.head_oid = Some(oid_of(1).as_str().into());
    previous.mark_history_requested();
    let mut same = SourceControlModel::ready(main_key(), &snapshot());
    same.head_oid = previous.head_oid.clone();
    previous.carry_mutation_into(&mut same);
    assert!(same.history_loading);
    let mut moved = SourceControlModel::ready(main_key(), &snapshot());
    moved.head_oid = Some(oid_of(2).as_str().into());
    previous.carry_mutation_into(&mut moved);
    assert!(!moved.history_requested());
    assert!(moved.wants_history());
    previous.history_failed("Failed".into());
    assert!(!previous.history_loading);
    assert!(
        previous.history_requested(),
        "failure requires explicit retry, not an automatic loop"
    );
    assert!(previous.can_load_history());
}

fn merge_in_progress(message: Option<&str>) -> crate::repository::InProgressOperation {
    crate::repository::InProgressOperation {
        kind: OperationKind::Merge,
        pending_commit: true,
        sequence: false,
        subject: None,
        progress: None,
        message: message.map(str::to_owned),
        extra_changed_files: 0,
    }
}

/// A panel bound to `main`, built from `snapshot`.
fn operation_panel(snapshot: &RepositorySnapshot) -> (SidebarModel, SidebarState) {
    let source = SourceControlModel::ready(main_key(), snapshot);
    let model = panel_model().with_source_control(Some(source));
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;
    (model, state)
}

/// Resolving every conflict in favour of ours leaves nothing staged, and the
/// merge commit is still required. The panel used to keep Commit disabled
/// until something was staged, so such a merge could not be finished here.
#[test]
fn an_all_ours_merge_is_committed_with_nothing_staged() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    snapshot.operation = Some(merge_in_progress(Some("Merge branch 'side'")));
    let (model, mut state) = operation_panel(&snapshot);
    let source = model.source_control.as_ref().unwrap();
    assert_eq!(source.staged_count, 0);
    assert!(source.concludes_operation());
    assert!(source.can_commit("Merge branch 'side'"));

    state.adopt_operation_message(source);
    assert_eq!(state.commit_message(), "Merge branch 'side'");
    let actions = frame_enter_presses(
        &headless_renderer(),
        git_panel(&model, &state, 380.0, false),
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            SidebarAction::Commit { message, amend: false, .. } if message == "Merge branch 'side'"
        )),
        "{actions:?}"
    );
    assert!(actions.iter().any(|action| matches!(
        action,
        SidebarAction::RequestAbortOperation {
            kind: OperationKind::Merge,
            ..
        }
    )));
    // The commit concludes the merge, so the banner offers no second
    // control for the same commit.
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, SidebarAction::ContinueOperation { .. }))
    );

    // Without a merge in progress the same empty index has nothing to commit.
    snapshot.operation = None;
    let source = SourceControlModel::ready(main_key(), &snapshot);
    assert!(!source.can_commit("anything"));
}

/// Git refuses any commit while a path is unmerged, so Commit, and a
/// rebase's Continue, wait until the last conflict is marked resolved.
#[test]
fn committing_and_continuing_wait_for_every_conflict() {
    let mut snapshot = snapshot();
    snapshot.operation = Some(merge_in_progress(None));
    let source = SourceControlModel::ready(main_key(), &snapshot);
    assert_eq!(source.conflict_count(), 1);
    assert!(source.staged_count > 0);
    assert!(!source.can_commit("message"));

    snapshot.operation = Some(crate::repository::InProgressOperation {
        kind: OperationKind::Rebase,
        pending_commit: false,
        sequence: false,
        subject: Some("side".into()),
        progress: Some((2, 5)),
        message: Some("theirs".into()),
        extra_changed_files: 0,
    });
    let (model, mut state) = operation_panel(&snapshot);
    state.adopt_operation_message(model.source_control.as_ref().unwrap());
    let renderer = headless_renderer();
    let continues = |model: &SidebarModel, state: &SidebarState| {
        frame_enter_presses(&renderer, git_panel(model, state, 380.0, false))
            .iter()
            .any(|action| {
                matches!(
                    action,
                    SidebarAction::ContinueOperation {
                        kind: OperationKind::Rebase,
                        ..
                    }
                )
            })
    };
    assert!(!continues(&model, &state), "a conflict is still unresolved");
    // Git continues a rebase only once nothing is left unstaged either.
    snapshot
        .status
        .entries
        .retain(|entry| !matches!(entry.area, ChangeArea::Conflict | ChangeArea::Unstaged));
    let (model, mut state) = operation_panel(&snapshot);
    state.adopt_operation_message(model.source_control.as_ref().unwrap());
    assert!(continues(&model, &state));
}

/// Git's prepared message fills an empty draft once per operation, never a
/// draft the user wrote or emptied, and leaves with the operation.
#[test]
fn the_prepared_merge_message_fills_only_an_untouched_draft() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    snapshot.operation = Some(merge_in_progress(Some("Merge branch 'side'")));
    let (model, mut state) = operation_panel(&snapshot);
    let merging = model.source_control.clone().unwrap();

    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message(), "Merge branch 'side'");
    // Emptied by the user, it stays empty across later reads.
    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: String::new(),
    });
    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message(), "");

    // A draft the user wrote first is theirs.
    let (_, mut written) = operation_panel(&snapshot);
    written.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "my words".into(),
    });
    written.adopt_operation_message(&merging);
    assert_eq!(written.commit_message(), "my words");

    // An untouched adoption leaves once the merge is aborted.
    let (_, mut aborted) = operation_panel(&snapshot);
    aborted.adopt_operation_message(&merging);
    snapshot.operation = None;
    aborted.adopt_operation_message(&SourceControlModel::ready(main_key(), &snapshot));
    assert_eq!(aborted.commit_message(), "");
}

/// A worktree shown in a second inspector gets the message Git prepared for
/// its merge too, in its own draft and not the panel's.
#[test]
fn a_second_inspectors_merge_fills_its_own_draft() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    snapshot.operation = Some(merge_in_progress(Some("Merge branch 'side'")));
    let model = panel_model();
    let mut state = panel_state(&model);
    let merging = SourceControlModel::ready(fix_key(), &snapshot);

    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message_for(&fix_key()), "", "shown nowhere");
    state.set_secondary_worktrees(std::collections::HashSet::from([fix_key()]));
    state.adopt_operation_message(&merging);
    assert_eq!(state.commit_message_for(&fix_key()), "Merge branch 'side'");
    assert_eq!(state.commit_message(), "");

    snapshot.operation = None;
    state.adopt_operation_message(&SourceControlModel::ready(fix_key(), &snapshot));
    assert_eq!(state.commit_message_for(&fix_key()), "");
}

/// A conflicted row's stage control says what staging it means.
#[test]
fn a_conflicted_row_offers_to_mark_it_resolved() {
    let source = source_control();
    let conflict = source.group(ChangeArea::Conflict).unwrap();
    let row = &conflict.rows()[0];
    assert!(row.chrome.stage_name.starts_with("Mark "));
    assert!(row.chrome.stage_name.ends_with(" resolved"));
    let staged = source.group(ChangeArea::Unstaged).unwrap();
    assert!(staged.rows()[0].chrome.stage_name.starts_with("Stage "));
}

/// A raised confirmation runs exactly what it describes, and any answer
/// takes it down.
#[test]
fn a_git_confirmation_runs_what_it_describes() {
    let mut state = panel_state(&panel_model());
    let selection = vec![PathSelection::new(repo_path("f.txt"))];
    state.apply(&SidebarAction::RequestStageConflictMarkers {
        key: main_key(),
        selection: selection.clone(),
        paths: vec![repo_path("f.txt")],
    });
    let pending = state.pending_git_confirmation().unwrap();
    assert_eq!(
        pending.confirm_action(),
        SidebarAction::ConfirmStageConflictMarkers {
            key: main_key(),
            selection,
        }
    );
    state.apply(&SidebarAction::CancelGitConfirmation);
    assert!(state.pending_git_confirmation().is_none());

    state.apply(&SidebarAction::RequestAbortOperation {
        key: main_key(),
        kind: OperationKind::Rebase,
        extra_changed_files: 0,
    });
    let confirm = state.pending_git_confirmation().unwrap().confirm_action();
    state.apply(&confirm);
    assert!(state.pending_git_confirmation().is_none());
}

/// A confirmation belongs to the worktree it was raised for: one raised for
/// a worktree the panel does not show is not raised, and moving to another
/// worktree takes a raised one down rather than letting it act there.
#[test]
fn a_git_confirmation_stays_with_its_worktree() {
    let model = panel_model();
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::RequestAbortOperation {
        key: fix_key(),
        kind: OperationKind::Merge,
        extra_changed_files: 0,
    });
    assert!(
        state.pending_git_confirmation().is_none(),
        "fix-sidebar is not the bound worktree"
    );

    state.apply(&SidebarAction::RequestStageConflictMarkers {
        key: main_key(),
        selection: vec![PathSelection::new(repo_path("f.txt"))],
        paths: vec![repo_path("f.txt")],
    });
    assert!(state.pending_git_confirmation().is_some());
    assert!(state.sync_active_worktree(&model, &focus_on(&fix_key())));
    assert!(state.pending_git_confirmation().is_none());
    assert!(state.sync_active_worktree(&model, &focus_on(&main_key())));
    assert!(
        state.pending_git_confirmation().is_none(),
        "returning does not revive it"
    );
}

#[test]
fn accepts_confirmation_requires_an_exact_mounted_dialog_match() {
    let model = panel_model();
    let mut state = panel_state(&model);
    let key = main_key();
    let request = DiscardRequest {
        worktree: key.canonical_path.clone(),
        tracked: vec![PathSelection::new(repo_path("f.txt"))],
        untracked: Vec::new(),
        confirmed: false,
    };
    let forged_discard = SidebarAction::ConfirmDiscard {
        key: key.clone(),
        request: DiscardRequest {
            confirmed: true,
            ..request.clone()
        },
    };
    let forged_abort = SidebarAction::ConfirmAbortOperation {
        key: key.clone(),
        kind: OperationKind::Rebase,
    };

    // Without a mounted dialog, confirmations are refused while ordinary actions pass.
    assert!(!state.accepts_confirmation(&forged_discard));
    assert!(!state.accepts_confirmation(&forged_abort));
    assert!(state.accepts_confirmation(&SidebarAction::Refresh));

    // Mounting a discard dialog admits only the exact confirmed request.
    state.apply(&SidebarAction::RequestDiscard {
        key: key.clone(),
        request: request.clone(),
    });
    assert!(state.accepts_confirmation(&forged_discard));
    assert!(!state.accepts_confirmation(&SidebarAction::ConfirmDiscard {
        key: key.clone(),
        request: DiscardRequest {
            confirmed: false,
            ..request.clone()
        },
    }));
    assert!(!state.accepts_confirmation(&SidebarAction::ConfirmDiscard {
        key: key.clone(),
        request: DiscardRequest {
            confirmed: true,
            tracked: vec![PathSelection::new(repo_path("other.txt"))],
            ..request
        },
    }));
    assert!(!state.accepts_confirmation(&forged_abort));

    // Mounting a Git confirmation admits only its exact `confirm_action`.
    state.apply(&SidebarAction::CancelDiscard);
    state.apply(&SidebarAction::RequestAbortOperation {
        key: key.clone(),
        kind: OperationKind::Rebase,
        extra_changed_files: 0,
    });
    assert!(state.accepts_confirmation(&forged_abort));
    assert!(
        !state.accepts_confirmation(&SidebarAction::ConfirmAbortOperation {
            key,
            kind: OperationKind::Merge,
        })
    );
}

fn picking(kind: OperationKind) -> crate::repository::InProgressOperation {
    crate::repository::InProgressOperation {
        kind,
        pending_commit: true,
        sequence: false,
        subject: Some("theirs".into()),
        progress: None,
        message: Some("theirs".into()),
        extra_changed_files: 0,
    }
}

fn panel_texts(model: &SidebarModel, state: &SidebarState) -> Vec<String> {
    laid_out_texts(
        git_panel(model, state, 380.0, false),
        Size::new(380.0, 4000.0),
    )
    .into_iter()
    .map(|(text, _)| text)
    .collect()
}

#[test]
fn too_many_untracked_files_are_said_and_never_called_clean() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    snapshot.status.untracked_omitted = true;
    snapshot.status.untracked_overflow = true;
    for operation in [None, Some(merge_in_progress(None))] {
        snapshot.operation = operation;
        let (model, state) = operation_panel(&snapshot);
        let texts = panel_texts(&model, &state);
        let says = |start: &str| texts.iter().any(|text| text.starts_with(start));
        assert!(
            says("Untracked") && says("Too many files to list"),
            "{texts:?}"
        );
        assert!(says("No tracked changes"), "{texts:?}");
        assert!(
            !says("Nothing to commit") && !says("No changes"),
            "{texts:?}"
        );
    }
}

/// Someone who wrote a message to amend one commit must see that another came
/// after it, and can't put the message on that one by pressing the button.
#[test]
fn an_amend_stops_when_the_last_commit_changes() {
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    let (mut model, mut state) = operation_panel(&snapshot);
    let warned = |model: &SidebarModel, state: &SidebarState| {
        panel_texts(model, state)
            .iter()
            .any(|text| text.starts_with("The last commit has changed"))
    };
    let amends = |model: &SidebarModel, state: &SidebarState| {
        frame_enter_presses(&headless_renderer(), git_panel(model, state, 380.0, false))
            .iter()
            .any(|action| matches!(action, SidebarAction::Commit { amend: true, .. }))
    };
    state.apply(&SidebarAction::CommitMessageChanged {
        key: main_key(),
        message: "Better words".into(),
    });
    state.apply(&SidebarAction::AmendChanged {
        key: main_key(),
        amend: true,
    });
    for (head, changed) in [("1".repeat(40), false), ("2".repeat(40), true)] {
        model.source_control.as_mut().unwrap().head_oid = Some(head.into());
        let source = model.source_control.as_ref().unwrap();
        assert_eq!(state.wants_amended_message(source), None);
        assert_eq!(warned(&model, &state), changed);
        assert_eq!(amends(&model, &state), !changed);
    }
}

/// A cherry-pick or revert whose changes are already present has nothing to
/// commit, and Git refuses to commit it empty, so the panel offers Skip and
/// keeps Commit disabled; only a merge concludes with nothing staged.
#[test]
fn an_empty_pick_offers_skip_rather_than_commit() {
    for kind in [OperationKind::CherryPick, OperationKind::Revert] {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        snapshot.operation = Some(picking(kind));
        let (model, mut state) = operation_panel(&snapshot);
        let source = model.source_control.as_ref().unwrap();
        assert!(!source.concludes_operation());
        assert!(source.can_skip());
        assert!(!source.can_commit("theirs"));

        state.adopt_operation_message(source);
        let actions = frame_enter_presses(
            &headless_renderer(),
            git_panel(&model, &state, 380.0, false),
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SidebarAction::SkipOperation { kind: skipped, .. } if *skipped == kind
            )),
            "{kind:?}: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SidebarAction::Commit { .. } | SidebarAction::ContinueOperation { .. }
            )),
            "{kind:?}: {actions:?}"
        );
        let texts = panel_texts(&model, &state);
        assert!(
            texts.iter().any(|text| text.contains("“theirs”")),
            "the banner names the commit by its subject: {texts:?}"
        );
    }

    // With the pick's changes staged, Commit concludes it and Skip is gone.
    let mut snapshot = snapshot();
    snapshot
        .status
        .entries
        .retain(|entry| entry.area != ChangeArea::Conflict);
    snapshot.status.dirty.conflicted = 0;
    snapshot.operation = Some(picking(OperationKind::CherryPick));
    let source = SourceControlModel::ready(main_key(), &snapshot);
    assert!(source.staged_count > 0);
    assert!(!source.can_skip());
    assert!(source.can_commit("theirs"));
}

/// A rebase step is committed through the commit box, whose button
/// continues the rebase with the message in the box, so the step has one
/// commit control; amending is not offered while an operation is stopped.
#[test]
fn a_rebase_step_is_committed_by_continuing_from_the_commit_box() {
    let mut snapshot = snapshot();
    snapshot
        .status
        .entries
        .retain(|entry| !matches!(entry.area, ChangeArea::Conflict | ChangeArea::Unstaged));
    snapshot.status.dirty.conflicted = 0;
    snapshot.operation = Some(crate::repository::InProgressOperation {
        kind: OperationKind::Rebase,
        pending_commit: false,
        sequence: false,
        subject: Some("side".into()),
        progress: Some((2, 5)),
        message: Some("theirs\n\nThe body.".into()),
        extra_changed_files: 0,
    });
    let (model, mut state) = operation_panel(&snapshot);
    let source = model.source_control.as_ref().unwrap();
    assert!(source.commits_by_continuing());
    state.adopt_operation_message(source);
    assert_eq!(state.commit_message(), "theirs\n\nThe body.");

    let actions = frame_enter_presses(
        &headless_renderer(),
        git_panel(&model, &state, 380.0, false),
    );
    let continues = actions
        .iter()
        .filter(|action| {
            matches!(
                action,
                SidebarAction::ContinueOperation {
                    kind: OperationKind::Rebase,
                    ..
                }
            )
        })
        .count();
    assert_eq!(continues, 1, "one control commits the step: {actions:?}");
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            SidebarAction::Commit { .. } | SidebarAction::AmendChanged { .. }
        )),
        "{actions:?}"
    );
    let texts = panel_texts(&model, &state);
    assert!(
        texts.iter().any(|text| text == "Continue rebase"),
        "{texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text == "Amend" || text == "Amend last commit"),
        "{texts:?}"
    );
}

/// A rebase stopped with nothing staged, at an `edit` or `break` or after a
/// step resolved to ours, goes on without a message, since Git commits
/// nothing for it. Skip is offered too, but not over unstaged edits, which
/// `git rebase --skip` would reset away.
#[test]
fn a_rebase_with_nothing_staged_continues_without_a_message() {
    let rebase = crate::repository::InProgressOperation {
        kind: OperationKind::Rebase,
        pending_commit: false,
        sequence: false,
        subject: Some("side".into()),
        progress: Some((2, 5)),
        message: None,
        extra_changed_files: 0,
    };
    let mut snapshot = snapshot();
    snapshot.status.entries.clear();
    snapshot.status.dirty.conflicted = 0;
    snapshot.operation = Some(rebase);
    let (model, state) = operation_panel(&snapshot);
    let source = model.source_control.as_ref().unwrap();
    assert_eq!(state.commit_message(), "");
    assert!(source.can_skip());
    let actions = frame_enter_presses(
        &headless_renderer(),
        git_panel(&model, &state, 380.0, false),
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            SidebarAction::ContinueOperation {
                kind: OperationKind::Rebase,
                ..
            }
        )),
        "{actions:?}"
    );

    let mut edited = super::test_support::snapshot();
    edited
        .status
        .entries
        .retain(|entry| entry.area == ChangeArea::Unstaged);
    edited.status.dirty.conflicted = 0;
    edited.operation = snapshot.operation.clone();
    let source = SourceControlModel::ready(main_key(), &edited);
    assert!(!source.group(ChangeArea::Unstaged).unwrap().rows.is_empty());
    assert_eq!(source.staged_count, 0);
    assert!(
        !source.can_skip(),
        "skipping would reset the unstaged edits"
    );
    // Git will not continue over them either, so the box says what to do.
    let (model, state) = operation_panel(&edited);
    let actions = frame_enter_presses(
        &headless_renderer(),
        git_panel(&model, &state, 380.0, false),
    );
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, SidebarAction::ContinueOperation { .. })),
        "{actions:?}"
    );
    let texts = panel_texts(&model, &state);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("Stage or discard the unstaged changes")),
        "{texts:?}"
    );
}

/// While the pointer rests on the Attention list, rows stay where they were
/// as their agents change state, and settle once it leaves.
#[test]
fn attention_rows_hold_still_under_the_pointer() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let working = CardId::from_uuid(Uuid::from_u128(81));
    let waiting = CardId::from_uuid(Uuid::from_u128(82));
    let asking = CardId::from_uuid(Uuid::from_u128(83));
    let durable = pane_workspace(&[
        (working, &feature.path),
        (waiting, &main.path),
        (asking, &main.path),
    ]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(
        working,
        project,
        feature.id,
        activity(ActivityState::Working),
    );
    state.set_agent_activity(waiting, project, main.id, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    let before = vec![
        SelectionRow::Project(project),
        SelectionRow::Card(waiting),
        SelectionRow::Card(working),
    ];
    assert_eq!(visible_selection_rows(&model, &state, false), before);

    let settled = sidebar_props(&model, &state);
    state.hover_list(&model, false, true);
    assert!(state.list_held());
    assert_ne!(settled, sidebar_props(&model, &state), "holding redraws");
    // The working agent comes to need the user, and the waiting one carries
    // on: neither row moves between the sections while the pointer stays.
    state.set_agent_activity(
        working,
        project,
        feature.id,
        activity(ActivityState::Waiting),
    );
    state.set_agent_activity(waiting, project, main.id, activity(ActivityState::Working));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(visible_selection_rows(&model, &state, false), before);
    // Once the agents are idle the rows still keep their places.
    state.set_agent_activity(working, project, feature.id, activity(ActivityState::Idle));
    refresh_attention(&mut state, &mut model, &durable);
    assert_eq!(visible_selection_rows(&model, &state, false), before);

    // A second report while held keeps the hold the pointer arrived to.
    state.hover_list(&model, false, true);
    assert_eq!(visible_selection_rows(&model, &state, false), before);
    // A question does not wait for the pointer to leave.
    state.set_agent_activity(asking, project, main.id, activity(ActivityState::Question));
    refresh_attention(&mut state, &mut model, &durable);
    assert!(visible_selection_rows(&model, &state, false).contains(&SelectionRow::Card(asking)));
    state.hover_list(&model, false, false);
    assert!(!state.list_held());
    // Settled: the waiting card now works, under Working, last.
    assert_eq!(
        visible_selection_rows(&model, &state, false).last(),
        Some(&SelectionRow::Card(waiting))
    );

    // Typing a search lists its matches as they are.
    state.hover_list(&model, false, true);
    state.apply(&SidebarAction::SearchChanged("agent".into()));
    assert!(!state.list_held());
}

/// The whole list shows the same rows held or not, so the pointer crossing it
/// draws none of them again. The Attention list and the rail still take their
/// holds, also when the reader turns to them with the pointer already there.
#[test]
fn the_pointer_crossing_the_whole_list_draws_no_row_again() {
    let (model, mut state, row) = progress_hold_fixture();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    let settled = sidebar_props(&model, &state);
    state.hover_list(&model, false, true);
    assert!(state.list_held(), "the list has heard of the pointer");
    assert_eq!(settled, sidebar_props(&model, &state));
    state.hover_list(&model, false, false);
    assert!(!state.list_held());
    assert_eq!(settled, sidebar_props(&model, &state));

    state.hover_list(&model, false, true);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(!state.list_held(), "its next move takes the hold");
    state.hover_list(&model, false, true);
    assert!(state.nav.held_in_progress(row));

    state.set_filter(SidebarFilter::All);
    state.hover_list(&model, true, true);
    assert!(state.nav.list_hold.is_held(), "the rail holds its rows");
}

/// While the pointer holds the Attention list, a row whose news puts it there
/// waits for it to leave, even one ordered above the row under
/// the pointer, so that row keeps its place (#4770). A question still joins
/// at once; see `attention_rows_hold_still_under_the_pointer`.
#[test]
fn a_row_listed_under_the_pointer_waits_rather_than_pushing_held_rows_down() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let earlier = CardId::from_uuid(Uuid::from_u128(84));
    let held = CardId::from_uuid(Uuid::from_u128(85));
    // Settled, the feature checkout's pane sorts first.
    let durable = pane_workspace(&[(earlier, &feature.path), (held, &main.path)]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(held, project, main.id, activity(ActivityState::Waiting));
    refresh_attention(&mut state, &mut model, &durable);
    let before = vec![SelectionRow::Project(project), SelectionRow::Card(held)];
    assert_eq!(visible_selection_rows(&model, &state, false), before);

    state.hover_list(&model, false, true);
    observe_unknown_outcome(&mut state, earlier, project, feature.id);
    refresh_attention(&mut state, &mut model, &durable);
    state.follow_list(&model, false);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        before,
        "the new row waits for the pointer"
    );
    state.hover_list(&model, false, false);
    assert_eq!(
        visible_selection_rows(&model, &state, false),
        vec![
            SelectionRow::Project(project),
            SelectionRow::Card(earlier),
            SelectionRow::Card(held),
        ],
        "and lands in its place once the pointer leaves"
    );
}

/// Work that starts while the pointer is on the list joins Working after
/// the rows held there.
#[test]
fn work_starting_under_the_pointer_joins_in_progress_after_held_rows() {
    use crate::agent::{Activity, ActivityState, Provider};
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let project = project_id(1);
    let main = model.projects[0].worktrees[0].clone();
    let feature = model.projects[0].worktrees[1].clone();
    let first = CardId::from_uuid(Uuid::from_u128(91));
    let second = CardId::from_uuid(Uuid::from_u128(92));
    let third = CardId::from_uuid(Uuid::from_u128(93));
    // Settled, the third pane, in the feature checkout, sorts first.
    let durable = pane_workspace(&[
        (first, &main.path),
        (second, &main.path),
        (third, &feature.path),
    ]);
    let activity = |state| Activity::new(Provider::Codex, state);
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    state.set_agent_activity(first, project, main.id, activity(ActivityState::Working));
    refresh_attention(&mut state, &mut model, &durable);
    let rows = |model: &SidebarModel, state: &SidebarState| {
        in_progress_rows(model, state, false)
            .iter()
            .map(|row| row.row())
            .collect::<Vec<_>>()
    };
    assert_eq!(rows(&model, &state), [SelectionRow::Card(first)]);
    state.hover_list(&model, false, true);
    let start = |state: &mut SidebarState, model: &mut SidebarModel, card, worktree| {
        state.set_agent_activity(card, project, worktree, activity(ActivityState::Working));
        refresh_attention(state, model, &durable);
        state.follow_list(model, false);
    };
    start(&mut state, &mut model, second, main.id);
    assert_eq!(
        rows(&model, &state),
        [SelectionRow::Card(first), SelectionRow::Card(second)],
        "the newcomer follows the held row"
    );
    // A later newcomer that sorts first does not move the earlier one.
    start(&mut state, &mut model, third, feature.id);
    assert_eq!(
        rows(&model, &state),
        [
            SelectionRow::Card(first),
            SelectionRow::Card(second),
            SelectionRow::Card(third)
        ],
    );
    state.hover_list(&model, false, false);
    assert_eq!(
        rows(&model, &state),
        [
            SelectionRow::Card(third),
            SelectionRow::Card(first),
            SelectionRow::Card(second)
        ],
        "and they take their own places once the pointer leaves"
    );
}

/// The compact rail keeps the rows it drew while the pointer is on it.
#[test]
fn compact_rail_rows_hold_still_under_the_pointer() {
    let mut model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    let channel_id = ChannelId::from_uuid(Uuid::from_u128(95));
    model.projects[0].channels.push(SidebarChannel::new(
        channel_id,
        "Investigate".into(),
        false,
        Some(crate::agent::ActivityState::Working),
        false,
        1,
        true,
        1,
    ));
    let mut state = SidebarState::default();
    let shows = |model: &SidebarModel, state: &SidebarState| {
        compact_rail_shows_channel(&state.nav, &model.projects[0].channels[0])
    };
    assert!(shows(&model, &state));
    state.hover_list(&model, true, true);
    model.projects[0].channels[0].activity = None;
    assert!(shows(&model, &state), "a row whose work ended stays drawn");
    state.release_list_hold();
    assert!(!shows(&model, &state), "and goes once released");
    // Work starting under the pointer waits for it to leave: the rail is in
    // list order, so the row would join above others and push them down.
    state.hover_list(&model, true, true);
    model.projects[0].channels[0].activity = Some(crate::agent::ActivityState::Working);
    state.follow_list(&model, true);
    assert!(
        !shows(&model, &state),
        "ordinary work waits for the pointer"
    );
    // A question does not wait, and stays drawn once answered while the
    // pointer is still there.
    model.projects[0].channels[0].activity = Some(crate::agent::ActivityState::Question);
    assert!(shows(&model, &state));
    state.follow_list(&model, true);
    model.projects[0].channels[0].activity = None;
    assert!(shows(&model, &state));
    state.hover_list(&model, true, false);
    assert!(!shows(&model, &state));
}

/// A worktree's agent works or replies while the pointer holds the rail:
/// the worktree waits for the pointer rather than joining among held rows,
/// unless its agent asks the user something (#4770).
#[test]
fn compact_rail_worktree_news_waits_for_the_pointer_unless_it_asks() {
    use crate::agent::{Activity, ActivityState, Provider};
    let model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    let project = project_id(1);
    let worktree = &model.projects[0].worktrees[1];
    let card = CardId::new();
    let mut state = SidebarState::default();
    let activity = |state: ActivityState| Activity::new(Provider::Codex, state);
    state.hover_list(&model, true, true);
    assert!(!compact_rail_shows_worktree(&state.nav, project, worktree));
    state.observe_agent_update(card, project, worktree.id);
    state.set_agent_activity(card, project, worktree.id, activity(ActivityState::Working));
    assert!(
        !compact_rail_shows_worktree(&state.nav, project, worktree),
        "work waits for the pointer"
    );
    state.set_agent_activity(
        card,
        project,
        worktree.id,
        activity(ActivityState::Approval),
    );
    assert!(
        compact_rail_shows_worktree(&state.nav, project, worktree),
        "an approval does not"
    );
    state.set_agent_activity(card, project, worktree.id, activity(ActivityState::Working));
    state.release_list_hold();
    assert!(
        compact_rail_shows_worktree(&state.nav, project, worktree),
        "and the work shows once the pointer leaves"
    );
}

/// While the pointer holds the rail, a channel ordered before a held one
/// that comes to have news waits for the pointer, so the held row under it
/// keeps its place; one asking the user joins at once (#4770).
#[test]
fn compact_rail_keeps_held_rows_in_place_as_earlier_channels_start() {
    let mut model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    let channel = |id: u128, title: &str, ordinal, activity| {
        SidebarChannel::new(
            ChannelId::from_uuid(Uuid::from_u128(id)),
            title.into(),
            false,
            activity,
            false,
            1,
            true,
            ordinal,
        )
    };
    model.projects[0]
        .channels
        .push(channel(98, "Earlier", 1, None));
    model.projects[0].channels.push(channel(
        99,
        "Held",
        2,
        Some(crate::agent::ActivityState::Working),
    ));
    let mut state = SidebarState::default();
    let drawn = |model: &SidebarModel, state: &SidebarState| {
        model.projects[0]
            .channels
            .iter()
            .filter(|channel| compact_rail_shows_channel(&state.nav, channel))
            .map(|channel| channel.title.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(drawn(&model, &state), ["Held"]);
    state.hover_list(&model, true, true);
    for activity in [
        crate::agent::ActivityState::Working,
        crate::agent::ActivityState::Idle,
    ] {
        model.projects[0].channels[0].activity = Some(activity);
        state.follow_list(&model, true);
        assert_eq!(drawn(&model, &state), ["Held"], "{activity:?} waits");
    }
    model.projects[0].channels[0] =
        channel(98, "Earlier", 1, None).with_attention(AttentionSummary::card(None, true, None));
    state.follow_list(&model, true);
    assert_eq!(drawn(&model, &state), ["Held"], "unread news waits");
    model.projects[0].channels[0].activity = Some(crate::agent::ActivityState::Approval);
    model.projects[0].channels[0] =
        model.projects[0].channels[0]
            .clone()
            .with_attention(AttentionSummary::card(
                Some(crate::agent::ActivityState::Approval),
                true,
                None,
            ));
    assert_eq!(
        drawn(&model, &state),
        ["Earlier", "Held"],
        "an approval does not"
    );
    state.hover_list(&model, true, false);
    assert_eq!(drawn(&model, &state), ["Earlier", "Held"]);
}

fn progress_hold_fixture() -> (SidebarModel, SidebarState, SelectionRow) {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let id = CardId::from_uuid(Uuid::from_u128(96));
    model.projects[0].panes.push(SidebarCard::new(
        id,
        "Working pane".into(),
        false,
        None,
        AttentionSummary {
            working: 1,
            ..AttentionSummary::default()
        },
    ));
    let mut state = expanded_worktree_state();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    (model, state, SelectionRow::Card(id))
}

#[test]
fn an_unreadable_projects_working_panes_stay_in_the_attention_list() {
    let (mut model, mut state, row) = progress_hold_fixture();
    state.hover_list(&model, false, true);
    assert!(visible_selection_rows(&model, &state, false).contains(&row));

    model.projects[0].unreachable = Some("No folder found at /repo/cagents".into());
    assert!(visible_selection_rows(&model, &state, false).contains(&row));
    assert!(!in_progress_rows(&model, &state, false).is_empty());
}

#[test]
fn folding_in_progress_releases_its_rows_and_the_folded_section_does_not_hold_them() {
    let (mut model, mut state, row) = progress_hold_fixture();
    state.hover_list(&model, false, true);
    assert!(state.nav.held_in_progress(row));

    assert!(state.toggle_in_progress());
    assert!(state.fold_in_progress());
    assert!(state.list_held(), "the untouched sections keep their holds");
    state.follow_list(&model, false);
    assert!(!state.nav.held_in_progress(row));

    model.projects[0].panes[0].attention = AttentionSummary::default();
    assert!(in_progress_rows(&model, &state, false).is_empty());
    assert!(!state.toggle_in_progress(), "unfolds immediately");
    assert!(state.list_held());
    assert!(!visible_selection_rows(&model, &state, false).contains(&row));
}

#[test]
fn sidebar_hover_preserves_hide_read_visibility_and_releases_when_search_closes() {
    let (mut model, mut state, _) = progress_hold_fixture();
    let id = CardId::from_uuid(Uuid::from_u128(97));
    model.projects[0].panes.push(SidebarCard::new(
        id,
        "Already read".into(),
        false,
        None,
        AttentionSummary::default(),
    ));
    state
        .nav
        .retained_attention
        .insert(SelectionRow::Card(id), Listing::Read);
    assert!(lists_kept_attention_rows(
        &filtered_projects(&model, &state, true),
        &[],
        &state.nav,
    ));

    state.apply(&SidebarAction::ToggleControls);
    state.apply(&SidebarAction::SearchChanged("Working pane".into()));
    assert!(!lists_kept_attention_rows(
        &filtered_projects(&model, &state, true),
        &[],
        &state.nav,
    ));
    state.hover_list(&model, true, true);
    let hold = state.nav.list_hold.get().unwrap();
    assert!(!hold.hide_read);
    assert!(!hold.listed.contains(&SelectionRow::Card(id)));
    state.apply(&SidebarAction::CloseControls);
    assert!(!state.list_held());
}

/// A channel's tooltip and accessible name list the members its badge
/// counts, then the other chats (#3593): two shells beside two ended
/// chats say both, one other chat is singular, and a channel whose
/// members are all it holds adds nothing after them.
#[test]
fn a_channel_describes_the_members_its_badge_counts() {
    use crate::agent::Provider;

    let row = |title: &str, chats: usize, members: ChannelMembers| {
        SidebarChannel::new(
            ChannelId::new(),
            title.into(),
            false,
            None,
            false,
            chats,
            true,
            0,
        )
        .with_members(members)
    };
    let mut shells = ChannelMembers::default();
    shells.add_terminal();
    shells.add_terminal();
    let mut agent = ChannelMembers::default();
    agent.add_agent(Provider::Claude, Standing::Idle);

    let channel = row("main", 2, shells);
    assert_eq!(
        channel.tooltip_for_test(),
        "main\n2 Terminals; 2 other chats"
    );
    assert_eq!(
        channel.accessible_name_for_test(),
        "Open channel main, 2 Terminals; 2 other chats"
    );
    assert_eq!(
        row("main", 2, agent).tooltip_for_test(),
        "main\nClaude Code, idle; 1 other chat"
    );
    assert_eq!(
        row("main", 0, shells).tooltip_for_test(),
        "main\n2 Terminals"
    );
    assert_eq!(
        row("main", 1, agent).tooltip_for_test(),
        "main\nClaude Code, idle"
    );

    // #8079: branch appears in tooltip and accessible name only when the title
    // does not already contain it.
    let named = row("Webhook retries", 1, agent).with_branch(Some("feat/webhook-retries".into()));
    assert_eq!(
        named.tooltip_for_test(),
        "Webhook retries\nClaude Code, idle\nBranch: feat/webhook-retries"
    );
    assert_eq!(
        named.accessible_name_for_test(),
        "Open channel Webhook retries, Claude Code, idle, Branch: feat/webhook-retries"
    );
    let matching = row(
        "New channel · feat/webhook-retries",
        0,
        ChannelMembers::default(),
    )
    .with_branch(Some("feat/webhook-retries".into()));
    assert!(!matching.tooltip_for_test().contains("Branch:"));
    assert!(!matching.accessible_name_for_test().contains("Branch:"));
    // A title that merely contains a short branch name as a substring ("Domain"
    // contains "main") must still show its branch.
    let substring =
        row("Domain model", 0, ChannelMembers::default()).with_branch(Some("main".into()));
    assert!(substring.tooltip_for_test().contains("Branch: main"));
    assert!(
        substring
            .accessible_name_for_test()
            .contains("Branch: main")
    );
}

/// How many scrollables an element mounts, and the height it lays out at
/// when offered far more than it needs.
fn scrollables_and_height(
    renderer: &cosmic::Renderer,
    mut element: Element<'_, SidebarAction>,
) -> (usize, f32) {
    use cosmic::iced::{
        Rectangle, Vector,
        advanced::widget::{Operation, operation},
    };

    #[derive(Default)]
    struct Count(usize);
    impl Operation for Count {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn scrollable(
            &mut self,
            _id: Option<&Id>,
            _bounds: Rectangle,
            _content_bounds: Rectangle,
            _translation: Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            self.0 += 1;
        }
    }

    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        renderer,
        &layout::Limits::new(Size::ZERO, Size::new(380.0, 100_000.0)),
    );
    let mut count = Count::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), renderer, &mut count);
    (count.0, node.size().height)
}

/// The inspector's card scrolls as one region, so its sections lay out at
/// their natural height with no scrollable of their own, in every view.
#[test]
fn inspector_panels_are_as_tall_as_their_content_and_never_scroll_themselves() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let panel = git_inspector_panel(&model, &state, false);
        let (scrollables, height) = scrollables_and_height(&renderer, panel.body);
        assert_eq!(scrollables, 0, "{tab:?}");
        assert!(height > 0.0 && height < 2_000.0, "{tab:?} is {height} tall");
    }
    let (scrollables, height) =
        scrollables_and_height(&renderer, files_inspector_panel(&model, &state, false).body);
    assert_eq!(scrollables, 0);
    assert!(height > 0.0 && height < 2_000.0, "Files is {height} tall");
    // The full-height panels keep scrolling their rows themselves.
    state.worktree_view.changes_tab = ChangesTab::Changes;
    let (scrollables, _) =
        scrollables_and_height(&renderer, git_panel(&model, &state, 380.0, false));
    assert_eq!(scrollables, 1);
}

/// The section is headed by the branch, with its controls compact at the end
/// of the row; the files filter belongs to Files, the tree/flat switch to a
/// list of changed files.
#[test]
fn inspector_panels_split_out_their_title_and_controls() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;
    let git = git_inspector_panel(&model, &state, false);
    assert_eq!(
        git.title.as_ref().map(|(title, _)| title.as_str()),
        Some("main")
    );
    assert_eq!(git.busy, None);
    // Push stands apart from the controls that arrange the rows.
    let upload = git
        .upload
        .expect("a branch ahead of its upstream is pushed");
    assert_eq!(
        accessible_names(&renderer, upload)
            .first()
            .map(String::as_str),
        Some("Push 2 commits to origin/main")
    );
    // What is wanted now and then waits in the inspector's menu.
    assert!(git.controls.is_empty());
    let names: Vec<_> = git
        .commands
        .iter()
        .map(|command| command.label.to_string())
        .collect();
    assert!(
        !names.iter().any(|name| name.starts_with("Push")),
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "Fetch from origin"),
        "{names:?}"
    );
    assert!(git.download.is_none(), "there is nothing to pull");
    // Copy branch belongs to the branch the title names, so it stays in
    // the header whether or not the list is shown.
    let copy_branch = git.copy_branch.expect("a branch can be copied");
    assert_eq!(copy_branch.label, "Copy branch");
    assert!(!names.iter().any(|name| name == "Copy branch"), "{names:?}");
    assert!(names.iter().any(|name| name == "View as tree"), "{names:?}");
    assert!(
        !names.iter().any(|name| name == "Filter files"),
        "{names:?}"
    );

    let files = files_inspector_panel(&model, &state, false);
    let names = accessible_names(&renderer, widget::row::with_children(files.controls).into());
    assert!(names.iter().any(|name| name == "Filter files"), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("View as")),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name.starts_with("Push")),
        "{names:?}"
    );

    // Commits to pull get a control of their own, and Fetch stays where it was.
    let mut behind = panel_model();
    behind.source_control.as_mut().unwrap().tracking = TrackingState::Compared {
        upstream: "refs/remotes/origin/main".into(),
        ahead: 0,
        behind: 3,
    };
    let git = git_inspector_panel(&behind, &state, false);
    let pull = git.download.expect("there are commits to pull");
    assert_eq!(
        accessible_names(&renderer, pull)
            .first()
            .map(String::as_str),
        Some("Pull 3 commits from origin/main")
    );
    assert!(
        git.commands
            .iter()
            .any(|command| command.label == "Fetch from origin")
    );

    // Before the worktree is read there is no title, only the spinner.
    let unbound_state = SidebarState::default();
    let unbound = git_inspector_panel(&model, &unbound_state, false);
    assert!(unbound.title.is_none());
}

/// The files-list filter toggle uses the filter glyph rather than search so it
/// stays distinct from the workspace Search view toggle on the same toolbar row,
/// while preserving its accessible labels in both closed and open states.
#[test]
fn files_filter_toggle_uses_filter_icon_and_keeps_labels() {
    assert_eq!(
        worktree_panel::files_filter_toggle_look(false),
        (Icon::Filter, "Filter files")
    );
    assert_eq!(
        worktree_panel::files_filter_toggle_look(true),
        (Icon::Filter, "Hide file filter")
    );

    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    let closed = files_inspector_panel(&model, &state, false).controls;
    let closed_names = accessible_names(&renderer, widget::row::with_children(closed).into());
    assert!(
        closed_names.iter().any(|name| name == "Filter files"),
        "{closed_names:?}"
    );

    state.worktree_view.files_filter_open = true;
    let open = files_inspector_panel(&model, &state, false);
    let open_names = accessible_names(&renderer, widget::row::with_children(open.controls).into());
    assert!(
        open_names.iter().any(|name| name == "Hide file filter"),
        "{open_names:?}"
    );
}

/// A failed push is a notice of its own for the app to draw above the rows,
/// which stay listed.
#[test]
fn an_inspector_panel_keeps_a_failed_push_apart_from_its_rows() {
    let renderer = headless_renderer();
    let mut model = panel_model();
    let state = panel_state(&model);
    assert!(git_inspector_panel(&model, &state, false).notices.is_none());
    model.source_control.as_mut().unwrap().error = Some(MutationProblem {
        headline: "Push was rejected".into(),
        cause: String::new(),
        output: None,
        behind: false,
    });
    let failed = git_inspector_panel(&model, &state, false);
    assert!(failed.notices.is_some());
    assert!(!accessible_names(&renderer, failed.body).is_empty());
}

/// More files than a page puts the page controls after the rows they turn,
/// inside the Files section: the card stacks other sections, and controls
/// pinned beneath all of them would sit under whichever was on screen.
#[test]
fn the_inspector_files_pager_follows_its_rows() {
    let renderer = headless_renderer();
    let mut model = panel_model();
    let paths: Vec<_> = (0..450)
        .map(|index| repo_path(&format!("file-{index:03}.txt")))
        .collect();
    model.source_control.as_mut().unwrap().files = file_rows(&paths);
    let state = panel_state(&model);
    let files = files_inspector_panel(&model, &state, false);
    let body = accessible_names(&renderer, files.body);
    let at = |wanted: &str| body.iter().position(|name| name == wanted);
    let next = at("Next page").expect("the pager");
    assert!(at("Previous page").is_some(), "{body:?}");
    let last_row = body
        .iter()
        .rposition(|name| name.starts_with("Open file "))
        .expect("file rows");
    assert!(last_row < next, "{body:?}");
}

/// The commit box comes with the Uncommitted view while there is something
/// to commit, and with nothing else. It heads the changes it commits, so a
/// long list never puts it out of reach, and it is part of the section
/// rather than pinned to the card beneath every section.
#[test]
fn the_inspector_commit_box_heads_the_uncommitted_view_only() {
    let renderer = headless_renderer();
    let model = panel_model();
    let mut state = panel_state(&model);
    for tab in ChangesTab::ALL {
        state.worktree_view.changes_tab = tab;
        let body = accessible_names(&renderer, git_inspector_panel(&model, &state, false).body);
        let commit = body.iter().position(|name| name == "Commit subject");
        assert_eq!(
            commit.is_some(),
            tab == ChangesTab::Changes,
            "{tab:?}: {body:?}"
        );
        if let Some(commit) = commit {
            let first_change = body
                .iter()
                .position(|name| {
                    PanelSection::ALL
                        .iter()
                        .any(|section| name == section.title())
                })
                .expect("a group of changes");
            assert!(commit < first_change, "{body:?}");
        }
    }
    let mut clean_model = panel_model();
    let mut clean = snapshot();
    clean.status.entries.clear();
    clean_model.source_control = Some(SourceControlModel::ready(main_key(), &clean));
    state.worktree_view.changes_tab = ChangesTab::Changes;
    let body = accessible_names(
        &renderer,
        git_inspector_panel(&clean_model, &state, false).body,
    );
    assert!(
        !body.iter().any(|name| name == "Commit subject"),
        "{body:?}"
    );
}

/// On the branch the Branch view would compare with, such as `main` beside
/// `origin/main`, there is no branch of its own to list: the view isn't
/// offered, and a Branch choice made on another worktree opens Uncommitted,
/// or History when nothing is uncommitted.
#[test]
fn the_inspector_offers_no_branch_view_on_the_base_branch() {
    let renderer = headless_renderer();
    let mut model = panel_model();
    model.source_control.as_mut().unwrap().branch_changes = BranchChanges::OnBase;
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Branch;
    let panel = git_inspector_panel(&model, &state, false);
    let tabs: Vec<_> = panel.tabs.iter().map(|tab| &*tab.label).collect();
    assert_eq!(tabs, ["Changes", "History"]);
    let body = accessible_names(&renderer, panel.body);
    assert!(body.iter().any(|name| name == "Commit subject"), "{body:?}");

    let mut clean = snapshot();
    clean.status.entries.clear();
    let mut source = SourceControlModel::ready(main_key(), &clean);
    source.branch_changes = BranchChanges::OnBase;
    assert_eq!(
        PanelView::Git(ChangesTab::Branch).shown(&source),
        PanelView::Git(ChangesTab::History)
    );
}

/// The push control names its destination as a branch and counts commits,
/// rather than spelling a refspec.
#[test]
fn the_push_control_counts_commits_to_a_named_branch() {
    let target = PushTarget::Upstream {
        remote: "origin".into(),
        remote_ref: ValidatedRefName::parse("refs/remotes/origin/main").unwrap(),
    };
    let tracking = |ahead, behind| TrackingState::Compared {
        upstream: "origin/main".into(),
        ahead,
        behind,
    };
    assert_eq!(
        push_label("main", &target, &tracking(1797, 0)),
        "Push 1,797 commits to origin/main"
    );
    assert_eq!(
        push_label("main", &target, &tracking(1, 2)),
        "Push 1 commit to origin/main. origin/main also has 2 commits that main doesn’t"
    );
    assert_eq!(
        push_label("main", &target, &TrackingState::NoUpstream),
        "Push main to origin/main"
    );
    assert_eq!(grouped_count(999), "999");
    assert_eq!(grouped_count(1_000_000), "1,000,000");
}

/// The Git views are tabs named for what they hold, and only the working
/// tree's, which waits to be committed, shows its count. The one on screen
/// raises nothing, the others switch to themselves; none is on screen beside
/// the files or a search of them.
#[test]
fn the_inspector_git_views_are_named_tabs() {
    let model = panel_model();
    let mut state = panel_state(&model);
    state.worktree_view.changes_tab = ChangesTab::Changes;
    let panel = git_inspector_panel(&model, &state, false);
    let shown: Vec<_> = panel
        .tabs
        .iter()
        .map(|tab| (&*tab.label, tab.count.as_ref().map(|(count, _)| &**count)))
        .collect();
    assert_eq!(
        shown,
        [("Changes", Some("4")), ("Branch", None), ("History", None)]
    );
    let switches = |tabs: Vec<crate::ui_controls::ViewTab<'_, SidebarAction>>| {
        let selected: Vec<_> = tabs.iter().map(|tab| tab.selected).collect();
        let renderer = headless_renderer();
        let raised: Vec<ChangesTab> =
            frame_enter_presses(&renderer, crate::ui_controls::pill_tabs(tabs))
                .into_iter()
                .filter_map(|action| match action {
                    SidebarAction::SetChangesTab { tab, .. } => Some(tab),
                    _ => None,
                })
                .collect();
        (selected, raised)
    };
    assert_eq!(
        switches(panel.tabs),
        (
            vec![true, false, false],
            vec![ChangesTab::Branch, ChangesTab::History]
        )
    );
    let beside_files = (vec![false; 3], ChangesTab::ALL.to_vec());
    assert_eq!(
        switches(files_inspector_panel(&model, &state, false).tabs),
        beside_files
    );
    let source = model.source_control.as_ref().unwrap();
    assert_eq!(
        switches(inspector_git_tabs(source, PanelScope::Standalone, false)),
        beside_files
    );
}

/// Changed files list flat until someone picks the tree, and a saved pick
/// survives a restart; a view saved before the pick was recorded wrote the
/// old tree default whether or not anyone chose it.
#[test]
fn changed_files_list_flat_until_the_tree_is_chosen() {
    let model = panel_model();
    let mut state = panel_state(&model);
    assert_eq!(state.change_list_mode(), FileListMode::Flat);
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    assert_eq!(state.change_list_mode(), FileListMode::Tree);
    let mut restored = panel_state(&model);
    restored.restore_view(state.saved_view());
    assert_eq!(restored.change_list_mode(), FileListMode::Tree);

    // An untouched default stays a default across a restart, so a later
    // change of default still reaches it.
    let mut untouched = panel_state(&model);
    untouched.restore_view(panel_state(&model).saved_view());
    assert_eq!(untouched.change_list_mode(), FileListMode::Flat);
    assert!(!untouched.change_list_mode_chosen);
    // A legacy view that recorded flat had it chosen.
    let mut legacy = serde_json::to_value(SidebarState::default().saved_view()).unwrap();
    legacy["change_list_mode"] = serde_json::json!("Flat");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("change_list_mode_chosen");
    let mut restored = panel_state(&model);
    restored.restore_view(serde_json::from_value(legacy).unwrap());
    assert!(restored.change_list_mode_chosen);

    let mut legacy = serde_json::to_value(SidebarState::default().saved_view()).unwrap();
    legacy["change_list_mode"] = serde_json::json!("Tree");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("change_list_mode_chosen");
    let mut restored = panel_state(&model);
    restored.restore_view(serde_json::from_value(legacy).unwrap());
    assert_eq!(restored.change_list_mode(), FileListMode::Flat);
}

#[test]
fn a_commit_time_reads_on_its_authors_clock() {
    let identity = |timestamp, offset_minutes| CommitIdentity {
        name: String::new(),
        email: String::new(),
        timestamp,
        offset_minutes,
    };
    assert_eq!(
        format_commit_time(&identity(1_796_683_320, 60)),
        "Monday, December 7, 2026 at 23:42 (UTC+01:00)"
    );
    assert_eq!(
        format_commit_time(&identity(1_796_683_320, -7 * 60)),
        "Monday, December 7, 2026 at 15:42 (UTC-07:00)"
    );
}

/// A history row reads its time relative to now, and again only once that
/// reads differently.
#[test]
fn a_history_row_reads_its_time_again_when_it_comes_due() {
    let calendar = |now: &str| {
        crate::ui_controls::Calendar::new(now.parse().unwrap(), jiff::tz::TimeZone::UTC)
    };
    let author = CommitIdentity {
        name: "Ada".into(),
        email: "ada@example.com".into(),
        // 2026-12-09T13:55:00Z
        timestamp: 1_796_824_500,
        offset_minutes: 60,
    };
    let mut row = CommitRow::new(
        &CommitSummary {
            oid: oid_of(1),
            parents: vec![],
            author: author.clone(),
            committer: author,
            subject: "Keep the locale in the cache key".into(),
            body: String::new(),
        },
        &calendar("2026-12-09T14:00:00Z"),
    );
    let short = oid_of(1).short().to_owned();
    assert_eq!(&*row.chrome.line, format!("{short} · Ada · 5 min ago"));
    assert_eq!(
        &*row.chrome.written,
        "Written Wednesday, December 9, 2026 at 14:55 (UTC+01:00)"
    );
    assert_eq!(
        row.chrome.here.as_deref(),
        Some("Wednesday, December 9, 2026 at 13:55 here")
    );
    row.relabel(&calendar("2026-12-09T14:00:59Z"));
    assert_eq!(&*row.chrome.line, format!("{short} · Ada · 5 min ago"));
    row.relabel(&calendar("2026-12-09T14:02:00Z"));
    assert_eq!(&*row.chrome.line, format!("{short} · Ada · 7 min ago"));
}

#[test]
fn a_folded_project_names_what_it_holds() {
    let of = |channels, others| folded_contents(channels, others, "worktree");
    assert_eq!(of(0, 1), "1 worktree");
    assert_eq!(of(3, 0), "3 channels");
    assert_eq!(of(1, 2), "1 channel, 2 worktrees");
}

#[test]
fn channel_and_pane_rows_open_in_a_new_slot_only_while_the_workspace_shows() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard, widget::operation},
        keyboard, mouse,
    };
    let renderer = headless_renderer();
    let channel = SelectionRow::Channel(ChannelId::new());
    let card = SelectionRow::Card(CardId::new());
    let project = SelectionRow::Project(project_id(1));
    let mut state = SidebarState::default();
    for row in [channel, card, project] {
        assert!(!state.opens_in_new_slot(row));
    }
    state.show_workspace_slots(true);
    assert!(state.opens_in_new_slot(channel));
    assert!(state.opens_in_new_slot(card));
    assert!(
        !state.opens_in_new_slot(project),
        "a checkout names a place, not a pane"
    );

    let enter = |modifiers| {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    };
    let middle = || Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle));
    let viewport = Rectangle::with_size(Size::new(120.0, 32.0));
    let target = Point::new(30.0, 16.0);
    for shown in [false, true] {
        state.show_workspace_slots(shown);
        let mut element = RowInteraction::selectable(
            button::custom(design::body("Channel"))
                .id(selection_row_focus_id(channel))
                .name("Channel")
                .width(120)
                .height(32)
                .into(),
            channel,
            &state.nav,
            true,
        );
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let mut dispatch = |event: Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(target),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        let expected = if shown {
            vec![SidebarAction::OpenInNewSlot(channel)]
        } else {
            Vec::new()
        };
        // Hover first, so the row knows the pointer is on it.
        dispatch(Event::Mouse(mouse::Event::CursorMoved { position: target }));
        assert_eq!(dispatch(middle()), expected, "middle-click, shown={shown}");
        // Unfocused, Ctrl+Enter is not the row's.
        assert!(dispatch(enter(keyboard::Modifiers::COMMAND)).is_empty());
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut operation::focusable::focus::<()>(selection_row_focus_id(channel)),
        );
        let mut dispatch = |event: Event| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(target),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        assert_eq!(
            dispatch(enter(keyboard::Modifiers::COMMAND)),
            expected,
            "Ctrl+Enter on the focused row, shown={shown}"
        );
    }
}

#[test]
fn a_row_says_how_to_open_it_in_a_new_slot_and_its_menu_does_so() {
    let channel = ChannelId::new();
    let card = CardId::new();
    assert_eq!(with_new_slot_hint(Cow::Borrowed("First"), false), "First");
    assert_eq!(
        with_new_slot_hint(Cow::Borrowed("First"), true),
        format!("First\n{NEW_SLOT_HINT}")
    );
    assert!(NEW_SLOT_HINT.starts_with("Middle-click or "));
    use widget::menu::Action as _;
    assert_eq!(
        ChannelContextCommand(channel, false, ChannelMenuCommand::OpenInNewSlot).message(),
        SidebarAction::OpenInNewSlot(SelectionRow::Channel(channel))
    );
    assert_eq!(
        CardContextCommand::OpenInNewSlot(card).message(),
        SidebarAction::OpenInNewSlot(SelectionRow::Card(card))
    );
}

#[test]
fn the_focused_row_probe_names_the_row_with_keyboard_focus() {
    use cosmic::iced::{
        Rectangle,
        advanced::widget::{Operation as _, operation},
    };
    let renderer = headless_renderer();
    let [first, second] = [
        SelectionRow::Channel(ChannelId::new()),
        SelectionRow::Card(CardId::new()),
    ];
    let state = SidebarState::default();
    let row = |row| {
        RowInteraction::selectable(
            button::custom(design::body("Row"))
                .id(selection_row_focus_id(row))
                .width(120)
                .height(32)
                .into(),
            row,
            &state.nav,
            true,
        )
    };
    let mut element: Element<'_, SidebarAction> =
        widget::column::with_children(vec![row(first), row(second)]).into();
    let mut tree = Tree::new(&element);
    let viewport = Rectangle::with_size(Size::new(120.0, 64.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let probe = |element: &mut Element<'_, SidebarAction>, tree: &mut Tree| {
        let mut probe = focused_row_probe(vec![first, second]);
        element.as_widget_mut().operate(
            tree,
            Layout::new(&node),
            &renderer,
            &mut operation::black_box::<_, ()>(&mut probe),
        );
        match probe.finish() {
            operation::Outcome::Some(found) => found,
            _ => panic!("the probe always answers"),
        }
    };
    assert_eq!(probe(&mut element, &mut tree), None);
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut operation::focusable::focus::<()>(selection_row_focus_id(second)),
    );
    assert_eq!(probe(&mut element, &mut tree), Some(second));
}

/// A diff pane steps through one Changes group in the order the panel lists
/// it, and a file that has left the group, as a staged one leaves Unstaged,
/// still has the neighbours it had there.
#[test]
fn a_review_steps_through_its_group_in_panel_order_after_a_file_leaves_it() {
    let paths = ["src/b.rs", "README.md", "src/a.rs", "docs/guide.md"];
    let model = |paths: &[&str]| {
        let mut snapshot = snapshot();
        snapshot.status.entries.clear();
        for path in paths {
            snapshot.status.entries.push(changed(
                repo_path(path),
                ChangeArea::Unstaged,
                ChangeKind::Modified,
                Some((1, 1)),
            ));
        }
        snapshot.status.entries.push(changed(
            repo_path("notes.md"),
            ChangeArea::Untracked,
            ChangeKind::Added,
            Some((3, 0)),
        ));
        SourceControlModel::ready(main_key(), &snapshot)
    };
    let source = model(&paths);
    let listed: Vec<RepoPath> = source
        .group(ChangeArea::Unstaged)
        .unwrap()
        .listed()
        .map(|row| row.entry.path.clone())
        .collect();
    assert_eq!(listed.len(), 4);
    let scope = ReviewScope::Changes(ChangeArea::Unstaged);
    let names = |position: &ReviewPosition| -> Vec<RepoPath> {
        position
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect()
    };
    for (index, path) in listed.iter().enumerate() {
        let position = source.review_position(&scope, path).unwrap();
        assert_eq!(
            names(&position),
            listed,
            "the panel's order, untracked apart"
        );
        assert_eq!(position.at, Ok(index));
        assert_eq!(
            position.neighbor(true).map(|file| file.path),
            listed.get(index + 1),
            "the last file is the end, not the first again"
        );
        assert_eq!(
            position.neighbor(false).map(|file| file.path),
            index.checked_sub(1).map(|index| &listed[index]),
        );
    }

    // The second file is staged: it is no longer listed, and steps go on
    // from where it was.
    let staged = &listed[1];
    let rest: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|path| repo_path(path) != *staged)
        .collect();
    let source = model(&rest);
    let position = source.review_position(&scope, staged).unwrap();
    assert_eq!(position.at, Err(1));
    assert_eq!(
        position.neighbor(true).map(|file| file.path),
        Some(&listed[2])
    );
    assert_eq!(
        position.neighbor(false).map(|file| file.path),
        Some(&listed[0])
    );

    let untracked = source
        .review_position(
            &ReviewScope::Changes(ChangeArea::Untracked),
            &repo_path("notes.md"),
        )
        .unwrap();
    assert_eq!(untracked.at, Ok(0));
    assert_eq!(untracked.neighbor(true), None);
    let conflicts = source
        .review_position(&ReviewScope::Changes(ChangeArea::Conflict), staged)
        .unwrap();
    assert!(
        conflicts.neighbor(true).is_none() && conflicts.neighbor(false).is_none(),
        "an empty group has nothing to step to"
    );
}

/// Bots counts the bots that stopped, wait or skipped a run,
/// which no channel row can show, in its name and tooltip, in either sidebar
/// mode, and says nothing at zero.
#[test]
fn automations_counts_the_automations_that_need_a_look() {
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    for mode in [SidebarMode::Expanded, SidebarMode::Compact] {
        let mut state = SidebarState::default();
        let names = |state: &SidebarState| {
            accessible_names(
                &headless_renderer(),
                view(&model, state, mode, DEFAULT_EXPANDED_WIDTH, false),
            )
        };
        let plain = names(&state);
        assert!(plain.contains(&"Bots".to_owned()), "{mode:?}: {plain:?}");
        assert!(state.set_automation_attention(2));
        assert!(!state.set_automation_attention(2), "unchanged");
        let named = names(&state);
        assert!(
            named.contains(&"Bots, 2 need a look".to_owned()),
            "{mode:?}: {named:?}"
        );
        // Its mark stands for what the name says, so it adds no node of its
        // own: only the control's name changes.
        let renamed: Vec<_> = named
            .iter()
            .map(|name| {
                if name == "Bots, 2 need a look" {
                    "Bots".to_owned()
                } else {
                    name.clone()
                }
            })
            .collect();
        assert_eq!(renamed, plain, "{mode:?}");
    }
}

/// A channel's unread news is said once, as the conversations it counts,
/// not again as an unread agent update (#7954).
#[test]
fn a_channel_says_its_unread_news_once() {
    let name = SidebarChannel::new(
        ChannelId::new(),
        "Chat".into(),
        false,
        None,
        true,
        1,
        true,
        0,
    )
    .accessible_name_for_test()
    .to_owned();
    assert!(name.contains("1 unread chat"), "{name}");
    assert!(!name.contains("unread agent update"), "{name}");
}

/// A member drag scrolls the list only near the list's own edges, and only
/// toward the edge the pointer moves toward. An unpinned project header's
/// bottom is not an edge: dragging the first channel below it used to scroll
/// the list up until the rows left the pointer and the drop was lost.
#[test]
fn member_drag_scrolls_only_toward_the_lists_own_edges() {
    use cosmic::iced::{
        Event, Point, Rectangle, Vector,
        advanced::{Shell, clipboard},
        mouse, window,
    };
    let renderer = headless_renderer();
    let sticky = row_interaction::StickyViewport::default();
    let rows: Vec<_> = (0..6)
        .map(|_| SelectionRow::Channel(ChannelId::new()))
        .collect();
    let members = RowInteraction::members(
        widget::column::with_children(rows.iter().map(|_| {
            button::custom(design::body("Channel"))
                .width(240)
                .height(PROJECT_HEADER_HEIGHT)
                .on_press(SidebarAction::OpenRepositoryPicker)
                .into()
        }))
        .into(),
        project_id(1),
        rows.clone(),
        Vec::new(),
        true,
    );
    let header = button::custom(design::body("Project"))
        .width(240)
        .height(PROJECT_HEADER_HEIGHT)
        .on_press(SidebarAction::ToggleProject(project_id(1)));
    let spacer = widget::Space::new().width(240).height(200);
    let mut element = RowInteraction::projects(
        widget::column::with_children(vec![
            spacer.into(),
            RowInteraction::group(header.into(), members, sticky.clone()),
        ])
        .into(),
        vec![None, Some(project_id(1))],
        true,
        sticky,
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(240.0, 1024.0)),
    );
    // At `offset`, the list shows content from `offset` to `offset + 300`.
    // The group's header sits at 200 and its six channels run from 232 to
    // 424.
    let height = 300.0;
    let mut drag = |offset: f32, from: Point, to: Point| {
        let viewport = Rectangle::new(Point::new(0.0, offset), Size::new(240.0, height));
        let mut dispatch = |event: Event, point: Point| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node).with_virtual_offset(Vector::new(0.0, offset)),
                mouse::Cursor::Available(point),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        };
        dispatch(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            from,
        );
        dispatch(Event::Mouse(mouse::Event::CursorMoved { position: to }), to);
        let scrolled = dispatch(
            Event::Window(window::Event::RedrawRequested(std::time::Instant::now())),
            to,
        )
        .into_iter()
        .filter(|message| matches!(message, SidebarAction::ScrollProjects(_)))
        .collect::<Vec<_>>();
        dispatch(Event::Window(window::Event::Unfocused), to);
        scrolled
    };
    let first = 200.0 + PROJECT_HEADER_HEIGHT;
    let row = PROJECT_HEADER_HEIGHT;
    assert!(
        drag(
            100.0,
            Point::new(100.0, first + 0.75 * row),
            Point::new(100.0, first + 0.25 * row)
        )
        .is_empty(),
        "dragging the first channel up below its unpinned header stays put",
    );
    let bottom = 100.0 + height;
    assert!(
        drag(
            100.0,
            Point::new(100.0, bottom - 8.0),
            Point::new(100.0, bottom - 16.0)
        )
        .is_empty(),
        "a row picked up at the bottom edge and moved up doesn't scroll down",
    );
    assert_eq!(
        drag(
            100.0,
            Point::new(100.0, bottom - 60.0),
            Point::new(100.0, bottom - 8.0)
        ),
        vec![SidebarAction::ScrollProjects(8.0)],
        "moving a row to the list's bottom edge scrolls the list down",
    );
    // Scrolled to 250, the header is pinned at the top and covers the
    // channels above 282.
    let pinned = 250.0 + row;
    assert!(
        drag(
            250.0,
            Point::new(100.0, pinned + 20.0),
            Point::new(100.0, pinned + 12.0)
        )
        .is_empty(),
        "nudging the row under a pinned header up doesn't scroll the list",
    );
    assert_eq!(
        drag(
            250.0,
            Point::new(100.0, pinned + 60.0),
            Point::new(100.0, pinned + 8.0)
        ),
        vec![SidebarAction::ScrollProjects(-8.0)],
        "moving a row up to a pinned header scrolls to the channels it covers",
    );
    // Scrolled to 130, the group ends at 424, inside the list's bottom zone.
    assert!(
        drag(130.0, Point::new(100.0, 340.0), Point::new(100.0, 416.0)).is_empty(),
        "the list doesn't scroll past the end of the dragged row's group",
    );
}

/// Opening a row as it is pressed can shorten the list, such as when the channel
/// left behind was empty and goes, and a list at its end then scrolls beneath the
/// held button. A hand that stays still has picked nothing up by that.
#[test]
fn a_list_that_scrolls_under_a_held_button_starts_no_drag() {
    use cosmic::iced::{
        Event, Point, Rectangle, Vector,
        advanced::{Shell, clipboard},
        mouse,
    };
    let renderer = headless_renderer();
    let rows: Vec<_> = (0..4)
        .map(|_| SelectionRow::Channel(ChannelId::new()))
        .collect();
    let row = PROJECT_HEADER_HEIGHT;
    let mut element = RowInteraction::members(
        widget::column::with_children(rows.iter().map(|_| {
            button::custom(design::body("Channel"))
                .width(240)
                .height(row)
                .on_press(SidebarAction::OpenRepositoryPicker)
                .acts_on_press(true)
                .into()
        }))
        .into(),
        project_id(1),
        rows.clone(),
        Vec::new(),
        true,
    );
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(240.0, 1024.0)),
    );
    // `at` is where the pointer is in the window, whose list starts at its top
    // and is scrolled by `offset`.
    let mut dispatch = |event: Event, at: Point, offset: f32| {
        let scrolled = Vector::new(0.0, offset);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node).with_virtual_offset(scrolled),
            mouse::Cursor::Available(at + scrolled),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::new(Point::ORIGIN + scrolled, Size::new(240.0, 2.0 * row)),
        );
        messages
    };
    let moved = |position| Event::Mouse(mouse::Event::CursorMoved { position });
    let held = Point::new(100.0, 1.5 * row);
    let still = Point::new(101.0, 1.5 * row);
    assert_eq!(
        dispatch(left_button(true), held, 2.0 * row),
        [SidebarAction::OpenRepositoryPicker]
    );
    assert_eq!(dispatch(moved(still), still, row), []);
    assert_eq!(dispatch(left_button(false), still, row), []);

    // Moving the hand still picks the row up, scrolled or not.
    let away = Point::new(100.0, 0.1 * row);
    dispatch(left_button(true), held, row);
    assert_eq!(dispatch(moved(away), away, row), []);
    assert_eq!(
        dispatch(left_button(false), away, row),
        [SidebarAction::ReorderMember {
            project: project_id(1),
            source: rows[2],
            before: Some(rows[1]),
        }]
    );
}

/// The main checkout stands for a Git project, the folder for a folder.
#[test]
fn a_project_is_named_by_its_main_checkout_or_its_folder() {
    let repo = ProjectId::new();
    let feature = WorktreeId::new();
    let folder = ProjectId::new();
    let mut notes = SidebarProject::new(
        folder,
        crate::repository::RepositoryId::new(),
        "notes".into(),
        "/notes".into(),
        Vec::new(),
        Vec::new(),
    );
    notes.kind = ProjectKind::Folder;
    let model = SidebarModel::ready(
        SidebarMode::Expanded,
        vec![
            SidebarProject::new(
                repo,
                crate::repository::RepositoryId::new(),
                "repo".into(),
                "/repo".into(),
                vec![
                    SidebarWorktree::from_durable(WorktreeId::new(), "/repo".into(), None),
                    SidebarWorktree::from_durable(feature, "/repo/.worktrees/feature".into(), None),
                ],
                Vec::new(),
            ),
            notes,
        ],
    );
    let main = model.project(repo).unwrap().main_key().unwrap();
    assert_eq!(main.canonical_path, PathBuf::from("/repo"));
    assert_ne!(main.worktree_id, feature);
    assert_eq!(
        model.project(folder).unwrap().main_key(),
        model.project(folder).unwrap().folder_key()
    );
}

#[test]
fn delete_focus_candidates_pick_siblings_parent_and_flat_neighbors() {
    use crate::repository_widget::RepositoryFile;
    let key = main_key();
    let file = |path: &str, directory: bool| RepositoryFile {
        path: PathBuf::from(path),
        directory,
        ..RepositoryFile::default()
    };
    let source = SourceControlModel::directory_listing(
        key.clone(),
        Arc::new(FolderListing {
            files: vec![
                file("docs", true),
                file("docs/only.md", false),
                file("src", true),
                file("src/a.rs", false),
                file("src/b.rs", false),
                file("src/c.rs", false),
                file("README.md", false),
            ],
            ..FolderListing::default()
        }),
    );
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::ToggleDirectory {
        key: key.clone(),
        path: repo_path("docs"),
    });
    state.apply(&SidebarAction::ToggleDirectory {
        key: key.clone(),
        path: repo_path("src"),
    });

    // Middle sibling -> next sibling first, then previous sibling, then parent.
    let middle = delete_focus_candidates(&state, &source, &repo_path("src/b.rs"));
    assert_eq!(middle[0], repo_path("src/c.rs"));
    assert_eq!(middle[1], repo_path("src/a.rs"));
    assert_eq!(middle[2], repo_path("src"));

    // Last sibling -> previous sibling first, then parent.
    let last = delete_focus_candidates(&state, &source, &repo_path("src/c.rs"));
    assert_eq!(last[0], repo_path("src/b.rs"));
    assert_eq!(last[1], repo_path("src"));

    // Sole child inside a folder -> parent folder first.
    let sole = delete_focus_candidates(&state, &source, &repo_path("docs/only.md"));
    assert_eq!(sole[0], repo_path("docs"));

    // Deleting an expanded folder skips all of its descendants.
    let folder = delete_focus_candidates(&state, &source, &repo_path("src"));
    assert_eq!(folder[0], repo_path("README.md"));
    assert!(
        folder
            .iter()
            .all(|path| !path.as_path().starts_with(Path::new("src"))),
        "descendants of a deleted folder cannot be candidates: {folder:?}"
    );

    // Filtered flat mode picks the next/previous matching file.
    state.apply(&SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: ".rs".into(),
    });
    let flat_mid = delete_focus_candidates(&state, &source, &repo_path("src/b.rs"));
    assert_eq!(flat_mid, vec![repo_path("src/c.rs"), repo_path("src/a.rs")]);
    assert_eq!(
        file_row_page_for(&state, &source, &repo_path("src/b.rs")),
        Some(0)
    );
    assert_eq!(
        file_row_page_for(&state, &source, &repo_path("docs")),
        None,
        "directories are hidden in filtered flat mode"
    );
}

#[test]
fn focus_and_reveal_file_row_focuses_target_scrolls_it_and_keeps_rows_nameless() {
    use crate::repository_widget::RepositoryFile;
    use cosmic::iced::{
        Rectangle, Vector,
        advanced::widget::{
            Operation,
            operation::{Focusable, Outcome, Scrollable},
        },
        futures::{FutureExt, StreamExt},
    };

    let renderer = headless_renderer();
    let key = main_key();
    let files: Vec<RepositoryFile> = (0..25)
        .map(|index| RepositoryFile {
            path: PathBuf::from(format!("file_{index:02}.rs")),
            ..RepositoryFile::default()
        })
        .collect();
    let source = SourceControlModel::directory_listing(
        key.clone(),
        Arc::new(FolderListing {
            files,
            ..FolderListing::default()
        }),
    );
    let mut model = panel_model();
    model.file_management = true;
    model.source_control = Some(source);
    let state = panel_state(&model);

    let mut element = file_panel(&model, &state, design::NAVIGATION_DEFAULT_WIDTH, false);
    let mut tree = Tree::new(&element);
    // Nameless-row invariant: none of the 25 file rows receives a widget Id.
    let named = control_ids(&element);
    assert!(
        !named.iter().any(|id| id.contains("file_")),
        "file rows must remain nameless to avoid take_all_named sweeps: {named:?}"
    );

    let viewport = Rectangle::with_size(Size::new(design::NAVIGATION_DEFAULT_WIDTH, 220.0));
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );

    // Focus a row far below the fold (file_20.rs) and run the chained reveal op.
    let target = repo_path("file_20.rs");
    let task: cosmic::iced::Task<()> = focus_and_reveal_file_row(
        &key,
        target.clone(),
        Some(new_entry_control_id(&key, false)),
    );
    let mut stream = cosmic::iced::runtime::task::into_stream(task).unwrap();
    let action = stream.next().now_or_never().unwrap().unwrap();
    let cosmic::iced::runtime::Action::Widget(mut operation) = action else {
        panic!("expected widget operation");
    };
    let mut passes = 0usize;
    loop {
        passes += 1;
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            operation.as_mut(),
        );
        match operation.finish() {
            Outcome::Chain(next) => operation = next,
            _ => break,
        }
    }
    assert_eq!(passes, 2, "focus pass chains into scroll reveal pass");

    // Verify the target row's Focusable button is focused and no other row is.
    #[derive(Default)]
    struct Inspect {
        worktree_id: Option<WorktreeId>,
        current: Option<RepoPath>,
        focused_rows: Vec<RepoPath>,
        scroll_y: Option<f32>,
        scroll_id: Option<Id>,
    }
    impl Operation<()> for Inspect {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation<()>)) {
            visit(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            match state.downcast_ref::<worktree_panel::FileRowMarker>() {
                Some(worktree_panel::FileRowMarker::Enter { worktree_id, path })
                    if Some(*worktree_id) == self.worktree_id =>
                {
                    self.current = Some(path.clone());
                }
                Some(worktree_panel::FileRowMarker::Exit) => {
                    self.current = None;
                }
                _ => {}
            }
        }
        fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
            if state.is_focused()
                && let Some(path) = &self.current
            {
                self.focused_rows.push(path.clone());
            }
        }
        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            _: Rectangle,
            translation: Vector,
            _: &mut dyn Scrollable,
        ) {
            if id == self.scroll_id.as_ref() {
                self.scroll_y = Some(translation.y);
            }
        }
    }
    let mut inspect = Inspect {
        worktree_id: Some(key.worktree_id),
        scroll_id: Some(files_scroll_id(&key)),
        ..Inspect::default()
    };
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut inspect);
    assert_eq!(inspect.focused_rows, vec![target]);
    assert!(
        inspect.scroll_y.is_some_and(|y| y > 0.0),
        "focusing an off-screen row must scroll the Files viewport: {:?}",
        inspect.scroll_y
    );

    // Focusing an absent row falls back to the supplied header control.
    let fallback = new_entry_control_id(&key, true);
    let absent: cosmic::iced::Task<()> =
        focus_and_reveal_file_row(&key, repo_path("missing.rs"), Some(fallback.clone()));
    let (focused_row, focused_control) = test_support::focused_file_row_or_control(
        absent,
        &key,
        &[repo_path("file_00.rs")],
        std::slice::from_ref(&fallback),
    );
    assert_eq!(focused_row, None);
    assert_eq!(focused_control, Some(fallback));
}

#[test]
fn attention_decisions_bar_shows_count_refresh_and_holds_height_under_hover() {
    let model = panel_model();
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    let names = |state: &SidebarState| {
        accessible_names(
            &headless_renderer(),
            view(
                &model,
                state,
                SidebarMode::Expanded,
                DEFAULT_EXPANDED_WIDTH,
                false,
            ),
        )
    };

    // Empty Attention shows no redundant Next decision bar.
    assert!(
        !names(&state)
            .iter()
            .any(|name| name.contains("Next decision"))
    );

    // Holding hover on empty Attention suppresses 0->1 pop-in shift until
    // the pointer leaves or release_list_hold runs.
    state.hover_list(&model, false, true);
    assert!(state.set_decisions(DecisionSummary {
        pending: 1,
        needs_refresh: 0,
        failed: 0,
    }));
    assert!(
        !names(&state)
            .iter()
            .any(|name| name.contains("Next decision"))
    );
    assert!(
        names(&state)
            .iter()
            .any(|name| name == "Show projects needing attention, 1 new"),
        "the attention control says so meanwhile"
    );
    state.release_list_hold();
    assert!(
        names(&state)
            .iter()
            .any(|name| name == "Next decision, 1 waiting for you")
    );

    // Pending decisions render the Next decision control with exact distinct count.
    assert!(state.set_decisions(DecisionSummary {
        pending: 3,
        needs_refresh: 1,
        failed: 2,
    }));
    assert!(
        names(&state)
            .iter()
            .any(|name| name == "Next decision, 3 waiting for you"),
        "{:?}",
        names(&state)
    );

    // Holding hover while the last decision and refresh caption settle keeps
    // both button and caption mounted so rows beneath never jump under the pointer.
    state.hover_list(&model, false, true);
    assert!(state.set_decisions(DecisionSummary::default()));
    let held = names(&state);
    assert!(
        held.iter().any(|name| name == "No pending decisions")
            && held.iter().any(|name| name == "No failed chats"),
        "{held:?}"
    );
    // Switching filter releases the hold cleanly without leaking.
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    // The strip is there whatever the list shows.
    assert!(state.set_decisions(DecisionSummary {
        pending: 0,
        needs_refresh: 0,
        failed: 2,
    }));
    assert!(
        names(&state)
            .iter()
            .any(|name| name == "Next failed chat, 2 failed"),
        "{:?}",
        names(&state)
    );
    assert!(state.set_decisions(DecisionSummary::default()));
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(
        !names(&state)
            .iter()
            .any(|name| name == "No pending decisions")
    );

    // Disconnected decisions surface a refresh cue instead of vanishing.
    assert!(state.set_decisions(DecisionSummary {
        pending: 0,
        needs_refresh: 1,
        failed: 0,
    }));
    assert!(
        names(&state)
            .iter()
            .any(|name| name == "Refresh decisions, 1 disconnected"),
        "{:?}",
        names(&state)
    );
}

/// A request that no open pane shows has a row under its project, folded or
/// open, that opens its review, and the Attention list names the project.
#[test]
fn a_project_offers_its_requests_that_no_pane_shows() {
    let renderer = headless_renderer();
    let entry = project();
    let id = entry.id;
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entry]);
    let mut state = SidebarState::default();
    let quiet = sidebar_props(&model, &state);
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    assert!(filtered_projects(&model, &state, false).is_empty());

    let request = ProjectRequest {
        id: uuid::Uuid::new_v4(),
        revision: 3,
        name: "Morning triage".into(),
        origin: "Asked by “Tidy the backlog”, which isn't open here.".into(),
    };
    let review = SidebarAction::ReviewRequest {
        id: request.id,
        revision: 3,
    };
    let requests = BTreeMap::from([(id, vec![request])]);
    assert!(state.set_project_requests(requests.clone()));
    assert!(!state.set_project_requests(requests));
    assert_eq!(filtered_projects(&model, &state, false).len(), 1);
    let offered = |state: &SidebarState, compact, modal_open| {
        frame_enter_presses(&renderer, body(&model, state, compact, modal_open)).contains(&review)
    };
    for compact in [false, true] {
        assert!(
            offered(&state, compact, false),
            "attention, compact {compact}"
        );
    }
    state.apply(&SidebarAction::SetFilter(SidebarFilter::All));
    for _ in 0..2 {
        for compact in [false, true] {
            assert!(offered(&state, compact, false), "all, compact {compact}");
        }
        assert!(!offered(&state, false, true), "offered behind a dialog");
        state.apply(&SidebarAction::ToggleProject(id));
    }
    // A search finds it by its name.
    for (query, found) in [("triage", 1), ("nothing like it", 0)] {
        state.apply(&SidebarAction::SearchChanged(query.into()));
        assert_eq!(
            filtered_projects(&model, &state, false).len(),
            found,
            "{query}"
        );
    }
    state.apply(&SidebarAction::SearchChanged(String::new()));
    // The row tells of it, so the heading does not repeat it.
    assert_eq!(state.project_attention(id).state(), None);
    assert_ne!(quiet, sidebar_props(&model, &state));

    assert!(state.set_project_requests(BTreeMap::new()));
    assert_eq!(quiet, sidebar_props(&model, &state));
}

#[test]
fn paths_told_apart_by_their_ends_compare_as_paths_do() {
    let paths = [
        "/", "/..", "a", "/a", "/a/", "/a/.", "/a//.//", "/a/..", "/a/b", "/a//b", "/a/./b",
        "/a/b/", "/a/b/.", "/a/ab", "/a/b.", "/a/b/..", "/ab", "/a/.b", "b", "",
    ]
    .map(std::path::Path::new);
    for path in paths {
        let is_path = super::same_path_as(path);
        for other in paths {
            assert_eq!(is_path(other), other == path, "{other:?} and {path:?}");
        }
    }
}

/// Technical error details on an unreadable or unavailable project start
/// collapsed behind a Details toggle and expand/collapse cleanly (#1114).
#[test]
fn unreadable_project_error_details_start_collapsed_and_toggle_open_and_closed() {
    let mut unreadable = project();
    let project_id = unreadable.id;
    unreadable.unreachable = Some("/work/cagents isn't there.".into());
    unreadable.unreachable_detail =
        Some("/work/cagents: No such file or directory (os error 2)".into());
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![unreadable]);
    model.unavailable_projects.push(UnavailableProject {
        name: "Shared tools".into(),
        repository: "/mnt/tools".into(),
        reason: "/mnt/tools isn't there.".into(),
        detail: Some("/mnt/tools: No such file or directory (os error 2)".into()),
        reloading: false,
    });
    let mut state = SidebarState::default();

    let texts_in = |state: &SidebarState| -> Vec<String> {
        drawn_texts(project_list(&model, state, false, false), 320.0)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    };

    let collapsed = texts_in(&state);
    assert!(
        collapsed.iter().any(|text| text == "Details"),
        "{collapsed:?}"
    );
    assert!(
        !collapsed.iter().any(|text| text.contains("os error 2")),
        "raw errno must stay hidden until expanded: {collapsed:?}"
    );

    let before = sidebar_props(&model, &state);
    state.apply(&SidebarAction::ToggleProjectErrorDetails(project_id));
    assert_ne!(sidebar_props(&model, &state), before);
    let expanded = texts_in(&state);
    assert!(
        expanded.iter().any(|text| text == "Hide details"),
        "{expanded:?}"
    );
    assert!(
        expanded
            .iter()
            .any(|text| text.contains("/work/cagents: No such file or directory (os error 2)")),
        "{expanded:?}"
    );
    assert!(
        !expanded
            .iter()
            .any(|text| text.contains("/mnt/tools: No such file")),
        "unavailable row stays collapsed: {expanded:?}"
    );

    state.apply(&SidebarAction::ToggleUnavailableErrorDetails(
        "/mnt/tools".into(),
    ));
    let both = texts_in(&state);
    assert!(
        both.iter()
            .any(|text| text.contains("/mnt/tools: No such file or directory (os error 2)")),
        "{both:?}"
    );

    state.clear_project_error_details(project_id);
    state.apply(&SidebarAction::ToggleUnavailableErrorDetails(
        "/mnt/tools".into(),
    ));
    let closed_again = texts_in(&state);
    assert!(
        !closed_again.iter().any(|text| text.contains("os error 2")),
        "{closed_again:?}"
    );
}

/// An unreadable project offers Close panes only while it holds open panes,
/// and keeps the button drawn (disabled) while a modal is open (#1114).
#[test]
fn unreadable_project_offers_close_panes_only_when_it_has_open_panes() {
    let mut unreadable = project();
    let project_id = unreadable.id;
    unreadable.unreachable = Some("/work/cagents isn't there.".into());
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![unreadable]);
    let mut state = SidebarState::default();

    let has_close_panes = |model: &SidebarModel, state: &SidebarState, modal_open: bool| {
        drawn_texts(project_list(model, state, false, modal_open), 320.0)
            .into_iter()
            .any(|(text, _)| text == "Close panes")
    };

    assert!(!has_close_panes(&model, &state, false));

    state.set_unreadable_with_panes([project_id].into_iter().collect());
    assert!(has_close_panes(&model, &state, false));
    assert!(
        has_close_panes(&model, &state, true),
        "Close panes stays drawn (disabled) under a modal"
    );

    // Nor does it need the checkouts, which a restart may never have listed.
    model.projects[0].worktrees.clear();
    assert!(has_close_panes(&model, &state, false));
    state.set_unreadable_with_panes(BTreeSet::new());
    assert!(!has_close_panes(&model, &state, false));
}

/// Hovering a change, branch, commit or compact folder row opens a tooltip
/// naming its full path (or rename), without repeating that path in the
/// control's accessible description (#1118).
#[test]
fn change_branch_and_commit_rows_show_full_path_tooltips_without_repeating_descriptions() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse, window,
    };
    use iced_accessibility::accesskit::Role;
    use std::time::{Duration, Instant};

    let deep_dir = "some/deeply/nested/dir";
    // Its row shows only what `some` above it leaves out, and is named in full.
    let deep_folder = format!("Folder {deep_dir}");
    let deep_file = "some/deeply/nested/dir/very_long_distinguishing_name.rs";
    let sibling_file = "some/sibling.rs";
    let rename_old = "old/deep/before.rs";
    let rename_new = "new/deep/after.rs";
    let rename_label = format!("{rename_old} → {rename_new}");
    let untracked_file = "untracked/chain/extra.txt";
    let conflict_file = "conflict/chain/clash.rs";

    let mut snap = snapshot();
    let mut staged_rename = changed(
        repo_path(rename_new),
        ChangeArea::Staged,
        ChangeKind::Renamed,
        None,
    );
    staged_rename.old_path = Some(repo_path(rename_old));
    let mut conflicted = changed(
        repo_path(conflict_file),
        ChangeArea::Conflict,
        ChangeKind::Unmerged,
        None,
    );
    conflicted.conflict = Some(ConflictKind::BothModified);
    snap.status.entries = vec![
        conflicted,
        staged_rename,
        changed(
            repo_path(deep_file),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        ),
        changed(
            repo_path(sibling_file),
            ChangeArea::Unstaged,
            ChangeKind::Modified,
            None,
        ),
        changed(
            repo_path(untracked_file),
            ChangeArea::Untracked,
            ChangeKind::Untracked,
            None,
        ),
    ];
    let diff_entries = || {
        vec![
            crate::repository::DiffEntry {
                path: repo_path(deep_file),
                old_path: None,
                kind: ChangeKind::Modified,
                added_lines: Some(4),
                removed_lines: Some(1),
            },
            crate::repository::DiffEntry {
                path: repo_path(sibling_file),
                old_path: None,
                kind: ChangeKind::Modified,
                added_lines: Some(1),
                removed_lines: Some(0),
            },
            crate::repository::DiffEntry {
                path: repo_path(rename_new),
                old_path: Some(repo_path(rename_old)),
                kind: ChangeKind::Renamed,
                added_lines: Some(0),
                removed_lines: Some(0),
            },
        ]
    };
    let author = CommitIdentity {
        name: "Author".into(),
        email: "author@example.com".into(),
        timestamp: 0,
        offset_minutes: 0,
    };
    let mut source = SourceControlModel::ready(main_key(), &snap);
    source.branch_changes =
        BranchChanges::Ready(Arc::new(BranchChangesModel::new(BranchComparison {
            base_ref: ref_name("refs/heads/trunk"),
            base_oid: oid_of(0x22),
            head: oid_of(0x11),
            merge_base: oid_of(0x22),
            entries: diff_entries(),
        })));
    source.commit_changes = Some(CommitChanges {
        commit: CommitRow::new(
            &CommitSummary {
                oid: oid_of(1),
                parents: vec![],
                author: author.clone(),
                committer: author,
                subject: "Deep paths".into(),
                body: String::new(),
            },
            &crate::ui_controls::Calendar::now(),
        ),
        visible_files: 200,
        result: Some(Ok(diff_entries())),
    });

    let mut model = panel_model();
    model.source_control = Some(source);
    let mut state = panel_state(&model);
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    let renderer = headless_renderer();

    let hover_row =
        |element: Element<'_, SidebarAction>, button_name: &str| -> (Option<String>, usize) {
            let mut host: Element<'_, Option<crate::interaction::SurfaceTip>> =
                crate::interaction::tip_host(element.map(|_| None), true, |tip| tip);
            let mut tree = Tree::new(host.as_widget());
            let viewport = Rectangle::with_size(Size::new(380.0, 1200.0));
            let node = host.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let a11y =
                host.as_widget()
                    .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
            let bounds = a11y
                .root()
                .iter()
                .chain(a11y.children())
                .find_map(|node| {
                    let node = node.node();
                    (node.role() == Role::Button && node.label() == Some(button_name))
                        .then(|| node.bounds())
                        .flatten()
                })
                .unwrap_or_else(|| panic!("missing button {button_name:?}"));
            let point = Point::new(
                bounds.x0 as f32 + 24.0,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            let mut shown: Option<crate::interaction::SurfaceTip> = None;
            let now = Instant::now() + Duration::from_secs(2);
            for event in [
                Event::Window(window::Event::Focused),
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Window(window::Event::RedrawRequested(now)),
            ] {
                let mut messages = Vec::new();
                host.as_widget_mut().update(
                    &mut tree,
                    &event,
                    Layout::new(&node),
                    mouse::Cursor::Available(point),
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut messages),
                    &viewport,
                );
                for tip in messages {
                    shown = tip;
                }
            }
            (
                shown.map(|tip| tip.body.plain()),
                crate::interaction::open_tooltips(&tree),
            )
        };

    // Changes tab — tree mode (nested compact folder + all four groups + rename).
    for (button_name, expected) in [
        (deep_folder.clone(), deep_dir.to_owned()),
        (format!("M {deep_file}"), deep_file.to_owned()),
        (format!("R {rename_label}"), rename_label.clone()),
        (
            format!("Untracked file {untracked_file}"),
            untracked_file.to_owned(),
        ),
        (
            format!("both modified {conflict_file}"),
            conflict_file.to_owned(),
        ),
    ] {
        let (tip, open) = hover_row(git_panel(&model, &state, 380.0, false), &button_name);
        assert_eq!(open, 1, "tree changes row {button_name}");
        assert_eq!(tip.as_deref(), Some(expected.as_str()), "{button_name}");
    }

    // Modal open suppresses the disabled row's tooltip.
    let (tip, open) = hover_row(
        git_panel(&model, &state, 380.0, true),
        &format!("M {deep_file}"),
    );
    assert_eq!((tip, open), (None, 0));

    // Accessible descriptions do not repeat the path already in the row's name.
    let descriptions = accessible_descriptions(&renderer, git_panel(&model, &state, 380.0, false));
    let description_of = |name: &str| {
        descriptions
            .iter()
            .find(|(label, _)| label == name)
            .map(|(_, description)| description.as_str())
            .unwrap_or_else(|| panic!("missing a11y node {name:?}"))
    };
    assert_eq!(description_of(&deep_folder), "");
    assert_eq!(
        description_of(&format!("M {deep_file}")),
        "Space stages it, Delete discards its changes"
    );

    // Changes tab — flat mode still shows the full path tooltip.
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Flat,
    });
    let (tip, open) = hover_row(
        git_panel(&model, &state, 380.0, false),
        &format!("M {deep_file}"),
    );
    assert_eq!(open, 1);
    assert_eq!(tip.as_deref(), Some(deep_file));

    // Branch tab — tree mode (nested compact folder + file row + rename).
    state.apply(&SidebarAction::SetChangeListMode {
        key: main_key(),
        mode: FileListMode::Tree,
    });
    state.worktree_view.changes_tab = ChangesTab::Branch;
    for (button_name, expected) in [
        (deep_folder.clone(), deep_dir.to_owned()),
        (deep_file.to_owned(), deep_file.to_owned()),
        (rename_label.clone(), rename_label.clone()),
    ] {
        let (tip, open) = hover_row(git_panel(&model, &state, 380.0, false), &button_name);
        assert_eq!(open, 1, "branch row {button_name}");
        assert_eq!(tip.as_deref(), Some(expected.as_str()), "{button_name}");
    }
    let branch_descriptions =
        accessible_descriptions(&renderer, git_panel(&model, &state, 380.0, false));
    for name in [deep_folder, deep_file.to_owned()] {
        let (_, desc) = branch_descriptions
            .iter()
            .find(|(label, _)| label == &name)
            .unwrap_or_else(|| panic!("missing branch a11y node {name:?}"));
        assert_eq!(desc, "", "branch row {name}");
    }

    // History tab — commit file rows (normal + rename).
    state.worktree_view.changes_tab = ChangesTab::History;
    for expected in [deep_file, rename_label.as_str()] {
        let (tip, open) = hover_row(git_panel(&model, &state, 380.0, false), expected);
        assert_eq!(open, 1, "commit row {expected}");
        assert_eq!(tip.as_deref(), Some(expected));
    }
    let commit_descriptions =
        accessible_descriptions(&renderer, git_panel(&model, &state, 380.0, false));
    let (_, desc) = commit_descriptions
        .iter()
        .find(|(label, _)| label == deep_file)
        .expect("commit file a11y node");
    assert_eq!(desc, "");
}

/// Moving between a change row and its hover actions (Stage / Discard) never
/// opens two tooltips at once.
#[test]
fn a_change_row_shows_only_one_tooltip_between_its_path_and_hover_actions() {
    use cosmic::iced::{
        Event, Point, Rectangle,
        advanced::{Shell, clipboard},
        mouse, window,
    };
    use iced_accessibility::accesskit::Role;
    use std::time::{Duration, Instant};

    let path = "some/deeply/nested/dir/file.rs";
    let mut model = panel_model();
    model.source_control = Some(changed_files(&[], &[path]));
    let state = panel_state(&model);
    let renderer = headless_renderer();

    let mut host: Element<'_, Option<crate::interaction::SurfaceTip>> =
        crate::interaction::tip_host(
            git_panel(&model, &state, 380.0, false).map(|_| None),
            true,
            |tip| tip,
        );
    let mut tree = Tree::new(host.as_widget());
    let viewport = Rectangle::with_size(Size::new(380.0, 600.0));
    let node = host.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, viewport.size()),
    );
    let a11y = host
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let bounds_of = |name: &str| {
        a11y.root()
            .iter()
            .chain(a11y.children())
            .find_map(|node| {
                let node = node.node();
                (node.role() == Role::Button && node.label() == Some(name))
                    .then(|| node.bounds())
                    .flatten()
            })
            .unwrap_or_else(|| panic!("missing button {name:?}"))
    };
    let row_bounds = bounds_of(&format!("M {path}"));
    let stage_bounds = bounds_of(&format!("Stage {path}"));
    let discard_bounds = bounds_of(&format!("Discard {path}"));

    let on_row = Point::new(
        row_bounds.x0 as f32 + 24.0,
        ((row_bounds.y0 + row_bounds.y1) / 2.0) as f32,
    );
    let center = |rect: iced_accessibility::accesskit::Rect| {
        Point::new(
            ((rect.x0 + rect.x1) / 2.0) as f32,
            ((rect.y0 + rect.y1) / 2.0) as f32,
        )
    };
    let on_stage = center(stage_bounds);
    let on_discard = center(discard_bounds);

    let mut shown: Option<crate::interaction::SurfaceTip> = None;
    let mut now = Instant::now();
    {
        let mut messages = Vec::new();
        host.as_widget_mut().update(
            &mut tree,
            &Event::Window(window::Event::Focused),
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    }
    let mut rest = |at: Point| -> (Option<String>, usize) {
        now = now.max(Instant::now()) + Duration::from_secs(2);
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Window(window::Event::RedrawRequested(now)),
        ] {
            let mut messages = Vec::new();
            host.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Available(at),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            for tip in messages {
                shown = tip;
            }
        }
        (
            shown.as_ref().map(|tip| tip.body.title().to_owned()),
            crate::interaction::open_tooltips(&tree),
        )
    };

    assert_eq!(rest(on_row), (Some(path.to_owned()), 1), "on the row");
    assert_eq!(
        rest(on_stage),
        (Some(format!("Stage {path}")), 1),
        "on Stage action"
    );
    assert_eq!(
        rest(on_discard),
        (Some(format!("Discard {path}")), 1),
        "on Discard action"
    );
    assert_eq!(rest(on_row), (Some(path.to_owned()), 1), "back on the row");
}

#[test]
fn escape_clears_files_filter_when_non_empty_and_propagates_when_empty() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Operation, operation},
    };
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Rectangle, Size, keyboard, mouse};

    #[derive(Debug, Clone)]
    enum Out {
        Sidebar(SidebarAction),
        Outer,
    }

    #[derive(Default)]
    struct Focused(Option<widget::Id>);
    impl Operation for Focused {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }

    let escape = Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });
    let previous = RepoPath::parse(Path::new("other.txt")).unwrap();
    let source = SourceControlModel::directory(main_key(), &[previous]);
    let model = panel_model().with_source_control(Some(source));
    let mut state = panel_state(&model);
    state.worktree_view.files_filter_open = true;
    state.worktree_view.files_query = "note".into();
    let id = files_filter_focus_id(&main_key());
    fn wrap<'a>(
        model: &'a SidebarModel,
        state: &'a SidebarState,
        modal_open: bool,
    ) -> Element<'a, Out> {
        crate::interaction::focused_unclaimed_key(
            worktree_sidebar(model, state, 380.0, modal_open, WorktreePanel::Files, false)
                .map(Out::Sidebar),
            |event| crate::ui_controls::is_escape(event).then_some(Out::Outer),
        )
    }
    let size = Size::new(380.0, 600.0);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();

    let cache = {
        let mut ui = UserInterface::build(
            wrap(&model, &state, false),
            size,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(id.clone()),
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(
                messages.as_slice(),
                [Out::Sidebar(SidebarAction::FilesQueryChanged { key, query })]
                    if *key == main_key() && query.is_empty()
            ),
            "{messages:?}"
        );
        let mut focused = Focused::default();
        ui.operate(&renderer, &mut focused);
        assert_eq!(focused.0, Some(id.clone()));
        ui.into_cache()
    };

    state.apply(&SidebarAction::FilesQueryChanged {
        key: main_key(),
        query: String::new(),
    });
    {
        let mut ui = UserInterface::build(wrap(&model, &state, false), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Out::Outer]),
            "empty Escape should propagate: {messages:?}"
        );
    }

    // While a modal is open, Escape must not clear the filter beneath it.
    state.worktree_view.files_query = "note".into();
    {
        let mut ui = UserInterface::build(
            wrap(&model, &state, true),
            size,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut operation::focusable::focus::<()>(id));
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Out::Outer]),
            "modal_open Escape should propagate: {messages:?}"
        );
    }
}

#[test]
fn bots_section_renders_pinned_bots_and_switches_into_bot_mode() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    let pinned_id = uuid::Uuid::from_u128(10);
    let unpinned_id = uuid::Uuid::from_u128(11);
    model.set_bots(vec![
        SidebarBot {
            id: pinned_id,
            revision: 1,
            name: "WhatsApp Bot".into(),
            pinned: true,
            enabled: true,
            working: false,
            warning: None,
            trigger_summary: "Trigger: wacli-ai".into(),
            ..Default::default()
        },
        SidebarBot {
            id: unpinned_id,
            revision: 1,
            name: "Nightly Triage".into(),
            pinned: false,
            enabled: true,
            working: false,
            end: Some(crate::bot::End::WaitsForInput),
            warning: None,
            trigger_summary: "Daily at 09:00".into(),
            ..Default::default()
        },
    ]);
    let mut state = SidebarState::default();

    let texts_of = |state: &SidebarState| -> Vec<String> {
        drawn_texts(
            view(
                &model,
                state,
                SidebarMode::Expanded,
                DEFAULT_EXPANDED_WIDTH,
                false,
            ),
            DEFAULT_EXPANDED_WIDTH,
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect()
    };

    let normal_text = texts_of(&state);
    assert!(normal_text.iter().any(|t| t == "Bots"), "{normal_text:?}");
    assert!(
        normal_text.iter().any(|t| t == "WhatsApp Bot"),
        "pinned bot must appear in normal sidebar: {normal_text:?}"
    );
    assert!(
        normal_text.iter().any(|t| t == "1 more bot"),
        "unpinned bot count row should show: {normal_text:?}"
    );
    assert!(
        !normal_text.iter().any(|t| t == "Nightly Triage"),
        "unpinned bot stays out of normal sidebar until Bot Mode or Attention: {normal_text:?}"
    );

    // Switching to Bot Mode replaces Projects with the full Pinned + More bots view.
    state.apply(&SidebarAction::EnterBotMode);
    assert!(state.bot_mode());
    let bot_mode_text = texts_of(&state);
    assert!(
        bot_mode_text.iter().any(|t| t == "WhatsApp Bot")
            && bot_mode_text.iter().any(|t| t == "Nightly Triage"),
        "Bot Mode must show both pinned and unpinned bots: {bot_mode_text:?}"
    );
    assert!(
        bot_mode_text.iter().any(|t| t == "Pinned")
            && bot_mode_text.iter().any(|t| t == "More bots"),
        "{bot_mode_text:?}"
    );

    // Filtering in Bot Mode narrows by bot name and trigger summary.
    state.apply(&SidebarAction::BotSearchChanged("wacli".into()));
    let filtered_text = texts_of(&state);
    assert!(
        filtered_text.iter().any(|t| t == "WhatsApp Bot")
            && !filtered_text.iter().any(|t| t == "Nightly Triage"),
        "{filtered_text:?}"
    );

    // Exiting Bot Mode restores Projects and clears the bot query.
    state.apply(&SidebarAction::ExitBotMode);
    assert!(!state.bot_mode());
    assert!(state.nav.bot_query.is_empty());

    // Attention filter in normal sidebar surfaces unpinned bots that need attention.
    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    let attention_text = texts_of(&state);
    assert!(
        attention_text.iter().any(|t| t == "Nightly Triage"),
        "unpinned bot needing attention must surface in Attention filter: {attention_text:?}"
    );
    assert!(
        attention_text
            .iter()
            .any(|t| t == "No projects need attention"),
        "Attention empty state must not claim 'Nothing needs your attention' while bots need attention: {attention_text:?}"
    );
    assert!(
        !attention_text
            .iter()
            .any(|t| t == "Nothing needs your attention"),
        "{attention_text:?}"
    );
}

#[test]
fn bot_initials_uses_first_two_words_with_single_word_fallback() {
    assert_eq!(bot_initials("WhatsApp Bot"), "WB");
    assert_eq!(bot_initials("Nightly Triage"), "NT");
    assert_eq!(bot_initials("Merged worktree check"), "MW");
    assert_eq!(bot_initials("Permission reviewer"), "PR");
    assert_eq!(bot_initials("Triage"), project_identity("Triage").0);
    assert_eq!(bot_initials("   "), "?");
}

/// As its chat is marked under its project. What holds a bot up is not that.
#[test]
fn a_bot_whose_last_run_failed_is_marked_as_a_failed_agent_is() {
    let mut bot = SidebarBot {
        id: uuid::Uuid::from_u128(30),
        revision: 1,
        name: "Nightly Triage".into(),
        pinned: true,
        enabled: true,
        working: false,
        warning: None,
        trigger_summary: "Daily at 09:00".into(),
        ..Default::default()
    };
    for (failed, news) in [
        (true, rail::News::Agent(AttentionState::Failed)),
        (false, rail::News::Warning),
    ] {
        bot.warning = Some(BotWarning {
            reason: "Last run failed".into(),
            failed,
        });
        assert_eq!(bots::bot_rail_badges(&bot).news, Some(news));
    }
}

/// One that cagents paused is marked until that is seen to. One the person
/// paused themselves only while there is something new about it.
#[test]
fn a_paused_bot_is_marked_only_for_what_there_is_to_see() {
    use crate::bot::End;
    use rail::News;
    let news = |bot: &SidebarBot| bots::bot_rail_badges(bot).news;
    let mut bot = paused_bot();
    assert_eq!(news(&bot), None);
    bot.notice = Some("Scheduled run skipped".into());
    assert_eq!(news(&bot), Some(News::Unread));
    // Not over the work it is at, which its row opens.
    bot.working = true;
    assert_eq!(news(&bot), None);
    bot.working = false;

    bot.warning = Some(BotWarning {
        reason: "Its project was closed.".into(),
        failed: false,
    });
    for notice in [Some("Automation paused".to_owned()), None] {
        bot.notice = notice;
        assert_eq!(news(&bot), Some(News::Warning), "{:?}", bot.notice);
    }
    // A run started by hand since then asks something.
    bot.end = Some(End::WaitsForInput);
    assert_eq!(news(&bot), Some(News::Agent(AttentionState::Waiting)));
}

/// A chat in a bot's place marks its row as a chat's own is marked: work under
/// way comes before what is new, and its name says either.
#[test]
fn a_bots_row_marks_a_chat_nobody_has_read() {
    use crate::bot::End;
    use rail::News;
    let mut bot = SidebarBot {
        id: uuid::Uuid::from_u128(32),
        name: "Triage".into(),
        pinned: true,
        enabled: true,
        facts: "~/project · Finished".into(),
        unread: true,
        ..SidebarBot::default()
    };
    let row = |bot: &SidebarBot| {
        let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
        model.set_bots(vec![bot.clone()]);
        let names = accessible_names(
            &headless_renderer(),
            view(
                &model,
                &SidebarState::default(),
                SidebarMode::Expanded,
                DEFAULT_EXPANDED_WIDTH,
                false,
            ),
        );
        let name = names.into_iter().find(|name| name.starts_with("Triage"));
        (bots::bot_rail_badges(bot).news, name.unwrap())
    };
    let named = |rest: &str| format!("Triage · ~/project · Finished{rest}");
    assert_eq!(row(&bot), (Some(News::Unread), named(" · Unread")));
    assert!(!bot.needs_attention());
    bot.working = true;
    assert_eq!(row(&bot), (None, named(" · Running")));
    bot.end = Some(End::WaitsForInput);
    bot.working = false;
    assert_eq!(
        row(&bot),
        (
            Some(News::Agent(AttentionState::Waiting)),
            named(" · Waiting for input")
        )
    );
}

/// Each row says what its bot needs, so the heading does only while they are
/// folded away or may be scrolled out of sight, with the most pressing one's
/// own mark, or where a notice tells of more.
#[test]
fn the_bots_heading_marks_only_what_no_row_beneath_it_says() {
    use crate::bot::End;
    use rail::News;
    let bot = |end, failed: Option<bool>| SidebarBot {
        end: Some(end),
        warning: failed.map(|failed| BotWarning {
            reason: "Last run failed".into(),
            failed,
        }),
        ..SidebarBot::default()
    };
    let failed = bot(End::Failed, Some(true));
    let waits = bot(End::WaitsForInput, None);
    let paused_by_cagents = SidebarBot {
        notice: Some("Automation paused".into()),
        ..bot(End::Paused, Some(false))
    };
    let paused_by_the_person = bot(End::Off, None);

    let all = [waits, paused_by_cagents, failed];
    let listed: Vec<_> = all.iter().collect();
    // What one waits for isn't among the things noticed.
    assert_eq!(bots::heading_news(&all, &listed, false, 2), None);
    assert_eq!(
        bots::heading_news(&all, &listed, false, 3),
        Some(News::Unread)
    );
    // One bot may have two of them: a run it missed, then one that failed.
    let mut both = all[2].clone();
    both.notice = Some("Scheduled run skipped".into());
    assert_eq!(bots::heading_news(&[both], &[], false, 2), None);
    // The first of a list too long to see at once.
    let long = [vec![all[1].clone()], vec![paused_by_the_person.clone(); 6]].concat();
    let listed: Vec<_> = long.iter().collect();
    assert_eq!(
        bots::heading_news(&long, &listed, false, 0),
        Some(News::Warning)
    );
    for (from, news) in [
        News::Agent(AttentionState::Waiting),
        News::Warning,
        News::Agent(AttentionState::Failed),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(bots::heading_news(&all[from..], &[], true, 3), Some(news));
    }
    // One the person paused asks for nothing, so what a notice says is of
    // another.
    let left = std::slice::from_ref(&paused_by_the_person);
    for folded in [false, true] {
        assert_eq!(bots::heading_news(left, &[], folded, 0), None);
        assert_eq!(bots::heading_news(left, &[], folded, 1), Some(News::Unread));
    }
}

/// A bot that only has news, as that it missed a run, says so where its row is
/// pointed at. As with a chat, that alone doesn't list it under Attention.
#[test]
fn a_bots_news_is_told_by_its_row_and_not_under_attention() {
    let missed = "Scheduled run skipped: This computer was asleep.";
    let bot = SidebarBot {
        id: uuid::Uuid::from_u128(31),
        name: "Nightly Triage".into(),
        pinned: true,
        enabled: true,
        facts: "~/project · Finished".into(),
        notice: Some(missed.into()),
        ..SidebarBot::default()
    };
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    model.set_bots(vec![bot]);
    let mut state = SidebarState::default();
    let names = |state: &SidebarState| {
        accessible_names(
            &headless_renderer(),
            view(
                &model,
                state,
                SidebarMode::Expanded,
                DEFAULT_EXPANDED_WIDTH,
                false,
            ),
        )
    };
    let row = format!("Nightly Triage · ~/project · Finished · {missed}");
    let listed = names(&state);
    assert!(listed.contains(&row), "{listed:?}");

    state.apply(&SidebarAction::SetFilter(SidebarFilter::Attention));
    let listed = names(&state);
    assert!(!listed.contains(&row), "{listed:?}");
}

/// What leads to the bots the sidebar doesn't list says how many of them need
/// a look, as nothing else does. The pinned ones say it themselves.
#[test]
fn what_leads_to_the_other_bots_says_how_many_need_a_look() {
    use crate::bot::End;
    let bot = |id, pinned, end| SidebarBot {
        id: uuid::Uuid::from_u128(id),
        name: format!("Bot {id}"),
        enabled: true,
        pinned,
        end,
        ..SidebarBot::default()
    };
    let state = SidebarState::default();
    let quiet = [bot(1, true, None), bot(2, false, None)];
    let pinned_asks = [bot(1, true, Some(End::WaitsForInput)), bot(2, false, None)];
    let other_asks = [bot(1, true, None), bot(2, false, Some(End::WaitsForInput))];
    for (mode, says) in [
        (
            SidebarMode::Expanded,
            [
                "1 more bot, switch sidebar to Bots",
                "1 more bot, switch sidebar to Bots",
                "1 more bot, 1 needs a look, switch sidebar to Bots",
            ],
        ),
        (
            SidebarMode::Compact,
            [
                "All bots (1 more)",
                "All bots (1 more)",
                "Bots, 1 needs a look",
            ],
        ),
    ] {
        for (bots, row) in [&quiet, &pinned_asks, &other_asks].into_iter().zip(says) {
            let mut model = SidebarModel::ready(mode, vec![project()]);
            model.set_bots(bots.to_vec());
            let names = accessible_names(
                &headless_renderer(),
                view(&model, &state, mode, DEFAULT_EXPANDED_WIDTH, false),
            );
            assert!(names.iter().any(|name| name == row), "{row}: {names:?}");
        }
    }
}

#[test]
fn normal_sidebar_search_filters_bots_and_hides_section_when_zero_match() {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    model.set_bots(vec![
        SidebarBot {
            id: uuid::Uuid::from_u128(20),
            revision: 1,
            name: "WhatsApp Bot".into(),
            pinned: true,
            enabled: true,
            working: false,
            warning: None,
            trigger_summary: "Trigger: wacli-ai".into(),
            ..Default::default()
        },
        SidebarBot {
            id: uuid::Uuid::from_u128(21),
            revision: 1,
            name: "Nightly Triage".into(),
            pinned: false,
            enabled: true,
            working: false,
            warning: None,
            trigger_summary: "Daily at 09:00".into(),
            ..Default::default()
        },
    ]);
    let mut state = SidebarState::default();
    state.nav.bots_collapsed = true;
    state.nav.controls_expanded = true;
    state.nav.query = "triage".into();

    let texts = |state: &SidebarState| -> Vec<String> {
        drawn_texts(
            view(
                &model,
                state,
                SidebarMode::Expanded,
                DEFAULT_EXPANDED_WIDTH,
                false,
            ),
            DEFAULT_EXPANDED_WIDTH,
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect()
    };

    let matched = texts(&state);
    assert!(
        matched.iter().any(|t| t == "Nightly Triage"),
        "normal sidebar search must surface matching unpinned bots even when collapsed: {matched:?}"
    );
    assert!(
        !matched.iter().any(|t| t == "WhatsApp Bot"),
        "non-matching pinned bot must be filtered out during search: {matched:?}"
    );

    state.nav.query = "zzzz-no-bot-matches".into();
    let unmatched = texts(&state);
    assert!(
        !unmatched.iter().any(|t| t == "Bots"),
        "Bots section must hide during search when 0 bots match: {unmatched:?}"
    );
}

#[test]
fn bot_mode_leads_to_run_history_and_commands_at_either_width() {
    let mut model = SidebarModel::ready(SidebarMode::Compact, vec![project()]);
    model.bot_list.command_requests = 2;
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::EnterBotMode);

    for (mode, width) in [
        (SidebarMode::Compact, COMPACT_WIDTH),
        (SidebarMode::Expanded, DEFAULT_EXPANDED_WIDTH),
    ] {
        let names = accessible_names(
            &headless_renderer(),
            view(&model, &state, mode, width, false),
        );
        for name in ["Run history", "Commands, 2 waiting for approval"] {
            assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
        }
    }
}

fn paused_bot() -> SidebarBot {
    use crate::bot::End;
    SidebarBot {
        id: uuid::Uuid::from_u128(40),
        name: "Weekly digest".into(),
        end: Some(End::Paused),
        states: vec!["Paused".into()],
        facts: "~/project · Paused · Every day at 09:00".into(),
        ..SidebarBot::default()
    }
}

/// Bot Mode, expanded, with `bots` and `list`.
fn bot_mode(bots: Vec<SidebarBot>, list: BotList) -> (SidebarModel, SidebarState) {
    let mut model = SidebarModel::ready(SidebarMode::Expanded, vec![project()]);
    model.set_bots(bots);
    model.bot_list = list;
    let mut state = SidebarState::default();
    state.apply(&SidebarAction::EnterBotMode);
    (model, state)
}

fn bot_mode_texts(model: &SidebarModel, state: &SidebarState) -> Vec<String> {
    drawn_texts(
        view(
            model,
            state,
            SidebarMode::Expanded,
            DEFAULT_EXPANDED_WIDTH,
            false,
        ),
        DEFAULT_EXPANDED_WIDTH,
    )
    .into_iter()
    .map(|(text, _)| text)
    .collect()
}

#[test]
fn a_bots_row_says_how_it_stands_and_the_filter_finds_that() {
    use crate::bot::End;
    let bot = |id, name: &str, end, state: &str| SidebarBot {
        id: uuid::Uuid::from_u128(id),
        name: name.into(),
        enabled: true,
        end: Some(end),
        states: vec![state.into()],
        ..SidebarBot::default()
    };
    let (model, mut state) = bot_mode(
        vec![
            bot(41, "Issue triage", End::Failed, "Failed"),
            bot(42, "Test runner", End::WaitsForInput, "Waiting for input"),
            bot(44, "Release notes", End::Off, "Off"),
            paused_bot(),
        ],
        BotList {
            loaded: true,
            requests: vec![BotRequest {
                id: uuid::Uuid::from_u128(43),
                name: "Nightly triage".into(),
                place: "~/project".into(),
            }],
            ..BotList::default()
        },
    );
    let texts = bot_mode_texts(&model, &state);
    for text in ["Failed", "Waiting", "Off", "Paused", "Waiting for approval"] {
        assert!(texts.iter().any(|t| t == text), "{text}: {texts:?}");
    }

    state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
    for (query, found) in [
        ("failed", vec!["Issue triage"]),
        ("wait", vec!["Test runner", "Nightly triage"]),
        ("paus", vec!["Weekly digest"]),
        ("09:00", vec!["Weekly digest"]),
    ] {
        state.apply(&SidebarAction::BotSearchChanged(query.into()));
        let texts = bot_mode_texts(&model, &state);
        for name in [
            "Issue triage",
            "Test runner",
            "Weekly digest",
            "Nightly triage",
        ] {
            assert_eq!(
                texts.iter().any(|t| t == name),
                found.contains(&name),
                "{query}: {texts:?}"
            );
        }
    }
    // Closing the filter lists them all again.
    state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
    assert!(
        bot_mode_texts(&model, &state)
            .iter()
            .any(|t| t == "Issue triage")
    );
}

#[test]
fn bot_mode_tells_loading_failure_and_none_apart() {
    for (loaded, failure, said) in [
        (false, None, "Loading bots…"),
        (false, Some("No daemon".into()), "Couldn't load bots"),
        (true, None, "Built-in"),
    ] {
        let (model, state) = bot_mode(
            Vec::new(),
            BotList {
                loaded,
                failure,
                ..BotList::default()
            },
        );
        let texts = bot_mode_texts(&model, &state);
        for other in ["Loading bots…", "Couldn't load bots", "Built-in"] {
            assert_eq!(texts.iter().any(|t| t == other), other == said, "{texts:?}");
        }
    }
}

/// What was read stands, and what couldn't be is said beside it.
#[test]
fn a_failed_read_is_said_beside_the_bots_loaded_before() {
    let list = || BotList {
        loaded: true,
        ..BotList::default()
    };
    let (model, state) = bot_mode(
        vec![paused_bot()],
        BotList {
            failure: Some("No daemon".into()),
            ..list()
        },
    );
    let texts = bot_mode_texts(&model, &state);
    for text in [
        "Couldn't refresh bots",
        "Retry",
        "Weekly digest",
        "Built-in",
    ] {
        assert!(texts.iter().any(|t| t == text), "{text}: {texts:?}");
    }

    let (model, state) = bot_mode(
        vec![paused_bot()],
        BotList {
            more: true,
            more_failure: Some("No daemon".into()),
            ..list()
        },
    );
    let texts = bot_mode_texts(&model, &state);
    for text in ["Couldn't load more bots", "Retry", "Weekly digest"] {
        assert!(texts.iter().any(|t| t == text), "{text}: {texts:?}");
    }
    crate::interaction::outwait_double_click();
    let sent = bot_mode_presses([(&model, "Retry"), (&model, "Retry")], &state);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::Bots(BotsAction::More)]),
        "{sent:?}"
    );

    // One Retry is for both.
    let (model, state) = bot_mode(
        vec![paused_bot()],
        BotList {
            failure: Some("No daemon".into()),
            more: true,
            more_failure: Some("No daemon".into()),
            ..list()
        },
    );
    let texts = bot_mode_texts(&model, &state);
    assert_eq!(texts.iter().filter(|text| *text == "Retry").count(), 1);
    assert!(!texts.iter().any(|text| text == "Load more"), "{texts:?}");
}

#[test]
fn a_filter_never_says_none_match_while_bots_are_still_to_load() {
    let said = |list: BotList| {
        let (model, mut state) = bot_mode(vec![paused_bot()], list);
        state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
        state.apply(&SidebarAction::BotSearchChanged("zebra".into()));
        assert!(state.searches_bots());
        bot_mode_texts(&model, &state)
    };
    let list = |more, reads_rest| BotList {
        loaded: true,
        more,
        reads_rest,
        ..BotList::default()
    };
    for (list, expected) in [
        (list(true, true), "Searching the rest of your bots…"),
        (list(true, false), "No matching bots among those loaded."),
        (list(false, false), "No matching bots."),
    ] {
        let texts = said(list);
        assert!(texts.iter().any(|t| t == expected), "{expected}: {texts:?}");
        assert_eq!(
            texts.iter().any(|t| t == "No matching bots."),
            expected == "No matching bots.",
            "{texts:?}"
        );
    }
}

/// They are more than what stands grouped above them.
#[test]
fn more_bots_heads_only_what_follows_another_group() {
    let list = |requests| BotList {
        loaded: true,
        requests,
        ..BotList::default()
    };
    let heads = |bots, list| {
        let (model, state) = bot_mode(bots, list);
        bot_mode_texts(&model, &state)
            .iter()
            .any(|t| t == "More bots")
    };
    assert!(!heads(vec![paused_bot()], list(Vec::new())));
    let pinned = SidebarBot {
        id: uuid::Uuid::from_u128(44),
        pinned: true,
        ..paused_bot()
    };
    assert!(heads(vec![pinned, paused_bot()], list(Vec::new())));
    let request = BotRequest {
        id: uuid::Uuid::from_u128(43),
        name: "Nightly triage".into(),
        place: "~/project".into(),
    };
    assert!(heads(vec![paused_bot()], list(vec![request])));
}

/// Presses `key` in the filter of Bot Mode and gives what that sends.
fn bot_filter_key(
    model: &SidebarModel,
    state: &SidebarState,
    modal_open: bool,
    key: cosmic::iced::keyboard::key::Named,
) -> Vec<SidebarAction> {
    use cosmic::iced::advanced::{clipboard, widget::operation};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, keyboard, mouse};
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut ui = UserInterface::build(
        view(
            model,
            state,
            SidebarMode::Expanded,
            DEFAULT_EXPANDED_WIDTH,
            modal_open,
        ),
        Size::new(DEFAULT_EXPANDED_WIDTH, 700.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::focusable::focus::<()>(bot_search_focus_id()),
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modified_key: keyboard::Key::Named(key),
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    messages
}

#[test]
fn escape_empties_the_bot_filter_and_then_puts_it_away() {
    use cosmic::iced::keyboard::key::Named::Escape;
    let list = BotList {
        loaded: true,
        ..BotList::default()
    };
    let (model, mut state) = bot_mode(vec![paused_bot()], list);
    state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
    state.apply(&SidebarAction::BotSearchChanged("week".into()));
    let sent = bot_filter_key(&model, &state, false, Escape);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::BotSearchChanged(query)] if query.is_empty()),
        "{sent:?}"
    );
    assert!(bot_filter_key(&model, &state, true, Escape).is_empty());

    state.apply(&sent[0]);
    assert!(state.bot_search_open());
    let sent = bot_filter_key(&model, &state, false, Escape);
    assert!(
        matches!(
            sent.as_slice(),
            [SidebarAction::Bots(BotsAction::ToggleSearch)]
        ),
        "{sent:?}"
    );
    state.apply(&sent[0]);
    assert!(!state.bot_search_open() && state.bot_mode());
}

/// One that isn't listed may be on a page not loaded, or have no project.
#[test]
fn enter_in_the_bot_filter_adds_only_a_built_in_that_is_offered() {
    use crate::automations::builtin;
    use cosmic::iced::keyboard::key::Named::Enter;
    let key = builtin::KEYS[0];
    for (more, takes_builtins) in [(false, true), (true, true), (false, false)] {
        let (model, mut state) = bot_mode(
            Vec::new(),
            BotList {
                loaded: true,
                more,
                takes_builtins,
                ..BotList::default()
            },
        );
        state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
        state.apply(&SidebarAction::BotSearchChanged(
            builtin::name(key).unwrap().into(),
        ));
        let sent = bot_filter_key(&model, &state, false, Enter);
        let adds = matches!(sent.as_slice(), [SidebarAction::AddBuiltinBot(_)]);
        assert_eq!(adds, !more && takes_builtins, "{sent:?}");
    }
}

#[test]
fn enter_in_the_bot_filter_opens_the_first_one_listed() {
    use cosmic::iced::keyboard::key::Named::Enter;
    let request = BotRequest {
        id: uuid::Uuid::new_v4(),
        name: "Weekly summary".into(),
        place: "project".into(),
    };
    let id = request.id;
    let (model, mut state) = bot_mode(
        vec![paused_bot()],
        BotList {
            loaded: true,
            requests: vec![request],
            ..BotList::default()
        },
    );
    state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
    state.apply(&SidebarAction::BotSearchChanged("weekly".into()));
    let sent = bot_filter_key(&model, &state, false, Enter);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::Bots(BotsAction::Review(first))] if *first == id),
        "{sent:?}"
    );
    state.apply(&SidebarAction::BotSearchChanged("digest".into()));
    let sent = bot_filter_key(&model, &state, false, Enter);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::OpenBot(_)]),
        "{sent:?}"
    );
}

#[test]
fn a_bots_menu_groups_what_its_row_offers() {
    use cosmic::widget::menu::Item;
    let words = |bot: &SidebarBot| {
        bots::bot_menu(bot)
            .into_iter()
            .map(|item| match item {
                Item::Button(label, icon, _) | Item::ButtonDisabled(label, icon, _) => {
                    assert!(icon.is_some(), "{label}");
                    label
                }
                Item::Divider => "-",
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    let mut bot = paused_bot();
    assert_eq!(
        words(&bot),
        [
            "Run now",
            "Turn on",
            "Edit",
            "-",
            "Pin",
            "Duplicate",
            "Export…",
            "-",
            "Remove…"
        ]
    );
    bot.pinned = true;
    assert_eq!(words(&bot)[4], "Unpin");
}

/// Presses and lets go of the mouse at bots' controls in Bot Mode, by name, with
/// the rows as `models` has them for either, and gives what that sends.
fn bot_mode_presses(steps: [(&SidebarModel, &str); 2], state: &SidebarState) -> Vec<SidebarAction> {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse};
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    let mut messages = Vec::new();
    for (step, (model, name)) in steps.into_iter().enumerate() {
        let content = view(
            model,
            state,
            SidebarMode::Expanded,
            DEFAULT_EXPANDED_WIDTH,
            false,
        );
        let content = crate::interaction::window_input(content, true);
        let mut ui = UserInterface::build(
            content,
            Size::new(DEFAULT_EXPANDED_WIDTH, 700.0),
            cache,
            &mut renderer,
        );
        let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
        let bounds = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .map(|node| node.node())
            .find(|node| node.label().is_some_and(|label| label.starts_with(name)))
            .and_then(|node| node.bounds())
            .unwrap_or_else(|| panic!("{name}"));
        // Near its start, clear of what stands at a row's end.
        let at = cosmic::iced::Point::new(
            bounds.x0 as f32 + 6.0,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: at }),
                Event::Mouse(if step == 0 {
                    mouse::Event::ButtonPressed(mouse::Button::Left)
                } else {
                    mouse::Event::ButtonReleased(mouse::Button::Left)
                }),
            ],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
    }
    messages
}

#[test]
fn the_list_is_exported_as_its_filter_shows_it_and_a_file_can_always_be_imported() {
    let loaded = || BotList {
        loaded: true,
        ..BotList::default()
    };
    let bot = |id, name: &str| SidebarBot {
        id: uuid::Uuid::from_u128(id),
        name: name.into(),
        enabled: true,
        ..SidebarBot::default()
    };
    let (none, state) = bot_mode(Vec::new(), loaded());
    let press = |model, state: &SidebarState, name| {
        bot_mode_presses([(model, name), (model, name)], state)
            .into_iter()
            .map(|sent| match sent {
                SidebarAction::Bots(action) => action,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(press(&none, &state, "Import bots"), [BotsAction::Import]);
    assert_eq!(press(&none, &state, "Export all bots"), []);
    // It isn't said that there are none before that is known.
    for (list, reason) in [
        (loaded(), "There are no bots to export"),
        (BotList::default(), "The bots are still being read"),
        (
            BotList {
                failure: Some("Not connected".into()),
                ..BotList::default()
            },
            "The bots couldn't be read",
        ),
    ] {
        assert_eq!(bots::nothing_to_export(&list), reason);
    }

    let (model, mut state) = bot_mode(vec![bot(41, "Triage"), bot(42, "Tests")], loaded());
    assert_eq!(
        press(&model, &state, "Export all bots"),
        [BotsAction::Export(None)]
    );
    state.apply(&SidebarAction::Bots(BotsAction::ToggleSearch));
    state.apply(&SidebarAction::BotSearchChanged("tri".into()));
    assert_eq!(
        press(&model, &state, "Export the bot shown"),
        [BotsAction::Export(Some(vec![uuid::Uuid::from_u128(41)]))]
    );
}

#[test]
fn a_press_stays_with_its_bot_and_paused_is_a_button_of_its_own() {
    let bot = |id, name: &str| SidebarBot {
        id: uuid::Uuid::from_u128(id),
        name: name.into(),
        enabled: true,
        ..SidebarBot::default()
    };
    let loaded = || BotList {
        loaded: true,
        ..BotList::default()
    };
    let first = [bot(41, "Issue triage"), bot(42, "Test runner")];
    let (both, state) = bot_mode(first.to_vec(), loaded());
    let (one, _) = bot_mode(first[1..].to_vec(), loaded());

    crate::interaction::outwait_double_click();
    let sent = bot_mode_presses([(&both, "Issue triage"), (&both, "Issue triage")], &state);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::OpenBot(id)] if *id == first[0].id),
        "{sent:?}"
    );
    // The other bot now stands where the press began.
    crate::interaction::outwait_double_click();
    let sent = bot_mode_presses([(&both, "Issue triage"), (&one, "Test runner")], &state);
    assert!(
        matches!(sent.as_slice(), [SidebarAction::OpenBot(id)] if *id == first[0].id),
        "{sent:?}"
    );

    // The first press of a double click opens what a bot is marked for, and
    // with that seen, the second would open its chat instead.
    let mut marked = first.to_vec();
    marked[0].notice = Some("Scheduled run skipped".into());
    let (marked, _) = bot_mode(marked, loaded());
    crate::interaction::outwait_double_click();
    let [opened, stray] = [&marked, &both]
        .map(|model| bot_mode_presses([(model, "Issue triage"), (model, "Issue triage")], &state));
    assert_eq!((opened.len(), stray.len()), (1, 0), "{opened:?} {stray:?}");

    let mut paused = paused_bot();
    paused.revision = 7;
    let (model, state) = bot_mode(vec![paused.clone()], loaded());
    crate::interaction::outwait_double_click();
    let sent = bot_mode_presses(
        [(&model, "Paused. Turn on"), (&model, "Paused. Turn on")],
        &state,
    );
    assert!(
        matches!(
            sent.as_slice(),
            [SidebarAction::Bots(BotsAction::Do { id, revision: 7, action: crate::bot::BotAction::Enable })]
                if *id == paused.id
        ),
        "{sent:?}"
    );
}

/// A bot or a page of all bots opens as its row is pressed, as a channel does,
/// wherever the button is let go.
#[test]
fn bot_mode_opens_what_its_rows_are_pressed_for() {
    let bot = SidebarBot {
        id: uuid::Uuid::from_u128(41),
        name: "Issue triage".into(),
        enabled: true,
        ..SidebarBot::default()
    };
    let (model, state) = bot_mode(
        vec![bot.clone()],
        BotList {
            loaded: true,
            ..BotList::default()
        },
    );
    for (row, opens) in [
        ("Issue triage", SidebarAction::OpenBot(bot.id)),
        (
            "Run history",
            SidebarAction::Bots(BotsAction::Open(BotsPage::History)),
        ),
        (
            "Commands",
            SidebarAction::Bots(BotsAction::Open(BotsPage::Commands)),
        ),
    ] {
        crate::interaction::outwait_double_click();
        assert_eq!(
            bot_mode_presses([(&model, row), (&model, "Import bots")], &state),
            [opens],
            "{row}"
        );
    }
}

/// Which checkouts have a row, and so are read, in each way a project can be
/// shown, filtered, searched and folded.
#[test]
fn the_list_draws_the_checkouts_asked_for() {
    use crate::settings::SidebarWorktrees;
    let mut entity = project();
    entity.primary = Some(entity.worktrees[0].path.clone());
    entity.worktrees.push(worktree(4, "another", false));
    let id = entity.id;
    let ids = entity
        .worktrees
        .iter()
        .map(|worktree| worktree.id)
        .collect::<Vec<_>>();
    let model = SidebarModel::ready(SidebarMode::Expanded, vec![entity]);
    let entity = &model.projects[0];
    let mut counts = HashSet::new();
    for display in SidebarWorktrees::ALL {
        for filter in [SidebarFilter::All, SidebarFilter::Attention] {
            for query in ["", "fix", "cagents", "nothing like it"] {
                for (open, group) in [(true, false), (true, true), (false, true)] {
                    for selected in [None, Some(ids[0]), Some(ids[2])] {
                        let mut state = SidebarState::default();
                        state.nav.sidebar_worktrees = display;
                        state.nav.filter = filter;
                        state.nav.query = query.into();
                        if !open {
                            state.nav.collapsed_projects.insert(id);
                        }
                        if group {
                            state.nav.expanded_worktree_groups.insert(id);
                        }
                        state.nav.selection =
                            selected.map(|worktree_id| SidebarSelection::Worktree {
                                project_id: id,
                                worktree_id,
                            });
                        let asked = |row: usize| {
                            let selected = selected == Some(ids[row]);
                            match query {
                                // A search finds rows in a folded project too.
                                "fix" => row == 1 || selected,
                                "cagents" => true,
                                "nothing like it" => selected,
                                _ if !open => false,
                                _ if display == SidebarWorktrees::Expanded || group => true,
                                _ => row == 0 || selected,
                            }
                        };
                        let expected = (0..ids.len())
                            .filter(|_| {
                                filter == SidebarFilter::All && display != SidebarWorktrees::Hidden
                            })
                            .filter(|row| asked(*row))
                            .map(|row| ids[row])
                            .collect::<HashSet<_>>();
                        let drawn = state
                            .drawn_worktrees(entity, false)
                            .into_iter()
                            .map(|worktree| worktree.id)
                            .collect::<HashSet<_>>();
                        let shown = visible_selection_rows(&model, &state, false)
                            .into_iter()
                            .filter_map(|row| match row {
                                SelectionRow::Worktree(_, worktree) => Some(worktree),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let in_order = state
                            .drawn_worktrees_in_order(entity, false)
                            .into_iter()
                            .map(|worktree| worktree.id)
                            .collect::<Vec<_>>();
                        let case =
                            format!("{display:?} {filter:?} {query:?} {open} {group} {selected:?}");
                        assert_eq!(drawn, expected, "{case}");
                        assert_eq!(
                            drawn,
                            shown.iter().copied().collect::<HashSet<_>>(),
                            "{case}"
                        );
                        assert_eq!(in_order, shown, "{case}");
                        counts.insert(drawn.len());
                    }
                }
            }
        }
    }
    assert_eq!(counts, HashSet::from([0, 1, 2, 3]), "each case arises");
}

/// What is read first follows the rows from the top, however they are sorted,
/// placed or searched, in the list and in the compact rail.
#[test]
fn the_drawn_checkouts_come_in_the_order_of_their_rows() {
    use crate::settings::{SidebarWorktrees, WorktreeSort};
    use crate::workspace_model::NavigationItem;
    let mut entity = project();
    entity.primary = Some(entity.worktrees[0].path.clone());
    for (id, branch) in [(4, "another"), (5, "suffix"), (6, "fix"), (7, "zebra")] {
        entity.worktrees.push(worktree(id, branch, false));
    }
    for (row, created) in entity.worktrees.iter_mut().zip([9, 3, 5, 1, 7]) {
        row.created_at_unix_ms = Some(created);
    }
    let id = entity.id;
    let mut placed = entity.clone();
    placed.navigation_order = [5, 0, 3]
        .iter()
        .filter_map(|row| entity.worktrees.get(*row))
        .map(|row| NavigationItem::Worktree(row.path.clone()))
        .collect();
    let mut orders = HashSet::new();
    for entity in [entity, placed] {
        let with_panes = entity
            .worktrees
            .iter()
            .map(|row| (id, row.id))
            .step_by(2)
            .collect::<Vec<_>>();
        let model = SidebarModel::ready(SidebarMode::Expanded, vec![entity]);
        let entity = &model.projects[0];
        for display in [SidebarWorktrees::Expanded, SidebarWorktrees::Grouped] {
            for sort in [
                WorktreeSort::Newest,
                WorktreeSort::Oldest,
                WorktreeSort::Alphabetical,
            ] {
                for query in ["", "fix"] {
                    for (compact, controls) in [(false, false), (true, false), (true, true)] {
                        let mut state = SidebarState::default();
                        state.nav.sidebar_worktrees = display;
                        state.nav.worktree_sort = sort;
                        state.nav.query = query.into();
                        state.nav.controls_expanded = controls;
                        state.nav.expanded_worktree_groups.insert(id);
                        state.nav.worktrees_with_panes.extend(with_panes.clone());
                        let rows = visible_selection_rows(&model, &state, compact)
                            .into_iter()
                            .filter_map(|row| match row {
                                SelectionRow::Worktree(_, worktree) => Some(worktree),
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        let in_order = state
                            .drawn_worktrees_in_order(entity, compact)
                            .into_iter()
                            .map(|worktree| worktree.id)
                            .collect::<Vec<_>>();
                        let case = format!("{display:?} {sort:?} {query:?} {compact} {controls}");
                        assert!(rows.len() > 1, "{case}");
                        // The rail's others follow the ones it draws.
                        assert_eq!(in_order[..rows.len()], rows, "{case}");
                        assert!(compact || in_order.len() == rows.len(), "{case}");
                        orders.insert(rows);
                    }
                }
            }
        }
    }
    assert!(orders.len() > 6, "the cases differ: {orders:?}");
}

/// The compact rail draws few of the checkouts it speaks for: those it draws
/// come first, and a search counts only while its popover is open.
#[test]
fn the_compact_rail_puts_the_checkouts_it_draws_before_those_it_counts() {
    let mut entity = project();
    entity.primary = Some(entity.worktrees[0].path.clone());
    entity.worktrees.push(worktree(4, "another", false));
    let id = entity.id;
    let ids = entity
        .worktrees
        .iter()
        .map(|worktree| worktree.id)
        .collect::<Vec<_>>();
    let model = SidebarModel::ready(SidebarMode::Compact, vec![entity]);
    let entity = &model.projects[0];
    let mut state = SidebarState::default();
    state.nav.sidebar_worktrees = crate::settings::SidebarWorktrees::Expanded;
    state.nav.selection = Some(SidebarSelection::Worktree {
        project_id: id,
        worktree_id: ids[2],
    });
    let drawn = |state: &SidebarState| {
        state
            .drawn_worktrees_in_order(entity, true)
            .into_iter()
            .map(|worktree| worktree.id)
            .collect::<Vec<_>>()
    };
    let rail = visible_selection_rows(&model, &state, true);
    assert!(rail.contains(&SelectionRow::Worktree(id, ids[2])));
    assert!(!rail.contains(&SelectionRow::Worktree(id, ids[0])));
    assert_eq!(drawn(&state), [ids[2], ids[0], ids[1]]);

    state.nav.selection = None;
    state.nav.query = "fix".into();
    assert_eq!(drawn(&state).len(), 3, "a query nobody can see");
    state.nav.controls_expanded = true;
    assert_eq!(drawn(&state), [ids[1]]);
}

/// The Abort button passes `extra_changed_files` to the confirmation dialog,
/// which says how many files they touch, and promises to give them back only
/// when there are any.
#[test]
fn abort_confirmation_reports_extra_changed_files_and_snapshot() {
    let mut snapshot = snapshot();
    snapshot.operation = Some(crate::repository::InProgressOperation {
        extra_changed_files: 3,
        ..merge_in_progress(None)
    });
    let (model, state) = operation_panel(&snapshot);
    let actions = frame_enter_presses(
        &headless_renderer(),
        git_panel(&model, &state, 380.0, false),
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            SidebarAction::RequestAbortOperation {
                kind: OperationKind::Merge,
                extra_changed_files: 3,
                ..
            }
        )),
        "{actions:?}"
    );

    let dialog_text = |extra_changed_files: u32| {
        let pending = GitConfirmation::AbortOperation {
            key: main_key(),
            kind: OperationKind::Rebase,
            extra_changed_files,
        };
        let texts: Vec<String> = laid_out_texts(
            git_confirmation_dialog(&pending, model.source_control.as_ref(), Id::new("abort")),
            Size::new(600.0, 400.0),
        )
        .into_iter()
        .map(|(text, _)| text)
        .collect();
        texts.join(" ")
    };

    let none = dialog_text(0);
    assert!(!none.contains("get them back"), "{none}");
    assert!(none.contains("A Git snapshot"), "{none}");

    let one = dialog_text(1);
    assert!(
        one.contains("the other changes you made, in 1 file."),
        "{one}"
    );
    assert!(one.contains("saved first"), "{one}");

    let many = dialog_text(3);
    assert!(
        many.contains("the other changes you made, in 3 files."),
        "{many}"
    );
    assert!(many.contains("saved first"), "{many}");
}
