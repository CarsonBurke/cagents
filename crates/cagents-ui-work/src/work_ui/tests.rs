use super::*;
use crate::work::{Column, Comparison, Dirty, Project, PullRequest};

/// Keyboard focus rings a card and leaves its fill alone, so the card
/// the keyboard is on never looks like the one under the pointer (#3660).
#[test]
fn a_focused_card_is_ringed_not_lifted() {
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        let cosmic::theme::Button::Custom {
            active,
            hovered,
            pressed,
            ..
        } = card_style()
        else {
            panic!("a custom style");
        };
        let resting = active(false, &theme);
        let focused = active(true, &theme);
        let hovered_card = hovered(false, &theme);
        assert_eq!(resting.outline_width, 0.0);
        assert!(focused.outline_width > 0.0);
        assert_eq!(focused.outline_color, design::focus_edge(&theme));
        assert_ne!(focused.outline_color, design::accent_color(&theme));
        assert_ne!(resting.border_color, design::accent_color(&theme));
        assert_eq!(focused.background, resting.background);
        assert_eq!(hovered_card.outline_width, 0.0);
        assert_ne!(focused.background, hovered_card.background);
        let both = hovered(true, &theme);
        assert_eq!(both.background, hovered_card.background);
        assert!(both.outline_width > 0.0);
        let pressed_focused = pressed(true, &theme);
        assert_eq!(pressed_focused.background, hovered_card.background);
        assert!(pressed_focused.outline_width > 0.0);
        assert_eq!(focused.border_color, resting.border_color);
    }
}

fn item(branch: &str, project: &str) -> Item {
    Item {
        project: PathBuf::from(format!("/repos/{project}/.git")),
        project_name: project.to_owned(),
        key: ItemKey::Branch(branch.to_owned()),
        branch: Some(branch.to_owned()),
        worktree: None,
        head: None,
        comparison: Some(Comparison {
            base: "origin/main".into(),
            ahead: 1,
            behind: 0,
        }),
        dirty: Some(Dirty::default()),
        pull_request: None,
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::InProgress,
        derived: Column::InProgress,
        pinned: false,
        head_comparison: None,
        subject: None,
        summary: None,
        size: None,
    }
}

fn board(items: Vec<Item>) -> Arc<Board> {
    let mut projects = items
        .iter()
        .map(|item| Project {
            repository: item.project.clone(),
            name: item.project_name.clone(),
            root: None,
            base: None,
            scanned_at_unix_ms: None,
            scan_error: None,
            forge: Forge::NotGitHub,
        })
        .collect::<Vec<_>>();
    projects.dedup();
    Arc::new(Board {
        generated_at_unix_ms: 1_000,
        stale_after_days: 7,
        projects,
        items,
        linear_unavailable: None,
    })
}

/// What the board shown calls each piece of work.
fn shown(state: &State) -> Vec<String> {
    let board = state.board.as_ref().expect("a board");
    board.items.iter().map(Item::label).collect()
}

fn version(revision: u64) -> BoardVersion {
    BoardVersion {
        daemon: Arc::new(crate::model::DaemonRun::from(
            crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::from("board-test"),
                boot_id: crate::model::BootId::from("board-test"),
                host_incarnation: crate::model::HostIncarnation::from("board-test"),
            },
        )),
        revision,
    }
}

fn watched(state: &mut State, revision: u64, board: Arc<Board>) {
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::Board {
            version: version(revision),
            board,
            first: false,
        },
    ));
}

fn connected(state: &mut State, revision: u64, board: Arc<Board>) {
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::Board {
            version: version(revision),
            board,
            first: true,
        },
    ));
}

const RATE_LIMIT: &str = "GitHub rate limit reached. Retrying at 18:42 UTC";

/// A board of `count` projects, each with a card, that GitHub's rate
/// limit stopped reading: the first three had never been read.
fn rate_limited(count: usize) -> Arc<Board> {
    let mut board = board(
        (0..count)
            .map(|index| item("main", &format!("project-{index:02}")))
            .collect(),
    );
    for (index, project) in Arc::make_mut(&mut board).projects.iter_mut().enumerate() {
        project.forge = if index < 3 {
            Forge::Unavailable {
                reason: RATE_LIMIT.into(),
            }
        } else {
            Forge::Synced {
                at_unix_ms: 1_000,
                error: Some(RATE_LIMIT.into()),
            }
        };
    }
    board
}

/// What `element` draws as text, in order, each with its bounds, laid
/// out `width` wide.
fn laid_out(mut element: Element<'_, Action>, width: f32) -> Vec<(String, iced::Rectangle)> {
    use cosmic::iced::advanced::{Layout, layout, widget::Tree};
    struct Texts<'a>(&'a mut Vec<(String, iced::Rectangle)>);
    impl iced::advanced::widget::Operation for Texts<'_> {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn text(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            bounds: iced::Rectangle,
            text: &str,
        ) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 40.0)),
    );
    let mut texts = Vec::new();
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut Texts(&mut texts),
    );
    texts
}

fn texts(element: Element<'_, Action>) -> Vec<String> {
    laid_out(element, 1200.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

#[test]
fn one_outage_s_request_details_do_not_make_it_many_problems() {
    assert!(same_reason(
        "gh: Something went wrong. Include `A1B2:3C4D:5E6F` when reporting this issue.",
        "gh: Something went wrong. Include `F9E8:7D6C:5B4A` when reporting this issue.",
    ));
    assert!(same_reason(
        "read tcp 10.0.0.2:54321->140.82.112.6:443: connection reset by peer",
        "read tcp 10.0.0.2:54399->140.82.112.6:443: connection reset by peer",
    ));
    assert!(!same_reason("gh: HTTP 502", "gh: HTTP 404"));
    assert!(!same_reason(
        "Could not resolve to a Repository with the name 'me/one12345'.",
        "Could not resolve to a Repository with the name 'me/two12345'.",
    ));
}

#[test]
fn one_rate_limit_reads_once_however_many_projects_it_stops() {
    let mut state = State::default();
    connected(&mut state, 1, rate_limited(16));
    let problems = problems(state.board.as_ref().unwrap(), None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    // Out of date for most, unknown for three: the account's one problem.
    assert_eq!(problems[0].kind, ProblemKind::PullRequestsStale);
    assert_eq!(problems[0].projects.len(), 16);
    assert_eq!(
        problems[0].unread,
        ["project-00", "project-01", "project-02"]
    );
    assert_eq!(
        problems[0].summary(),
        format!("Pull requests may be out of date: {RATE_LIMIT}")
    );

    let texts = texts(state.unread(None).unwrap());
    assert_eq!(
        texts,
        [
            format!("Pull requests may be out of date: {RATE_LIMIT}"),
            "· 16 projects".to_owned(),
        ],
    );
}

#[test]
fn a_reset_past_midnight_comes_after_one_before_it() {
    assert!(resets_later("00:10 UTC", "23:58 UTC"));
    assert!(!resets_later("23:58 UTC", "00:10 UTC"));
    assert!(resets_later("19:05 UTC", "17:59 UTC"));
    assert!(!resets_later("18:42 UTC", "18:42 UTC"));
}

#[test]
fn projects_that_heard_different_resets_share_the_latest() {
    let mut board = rate_limited(4);
    let projects = &mut Arc::make_mut(&mut board).projects;
    // Each project keeps the reset its own last poll heard.
    projects[0].forge = Forge::Unavailable {
        reason: "GitHub rate limit reached. Retrying at 17:59 UTC".into(),
    };
    projects[3].forge = Forge::Synced {
        at_unix_ms: 1_000,
        error: Some("GitHub rate limit reached. Retrying at 19:05 UTC".into()),
    };
    let problems = problems(&board, None);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        problems[0].reason,
        "GitHub rate limit reached. Retrying at 19:05 UTC"
    );
    assert_eq!(problems[0].projects.len(), 4);
}

#[test]
fn distinct_reasons_stay_distinct_and_the_widest_leads() {
    let mut board = rate_limited(6);
    let projects = &mut Arc::make_mut(&mut board).projects;
    projects[1].forge = Forge::Unavailable {
        reason: "gh is not signed in to github.example.com".into(),
    };
    projects[2].scan_error = Some("not a git repository".into());
    projects[4].scan_error = Some("permission denied".into());
    projects[5].scan_error = Some("permission denied".into());
    Arc::make_mut(&mut board).linear_unavailable = Some("no Linear API key".into());
    let problems = problems(&board, None);
    let described = problems
        .iter()
        .map(|problem| (problem.summary(), problem.projects.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        described,
        [
            (
                format!("Pull requests may be out of date: {RATE_LIMIT}"),
                vec![
                    "project-00",
                    "project-02",
                    "project-03",
                    "project-04",
                    "project-05"
                ],
            ),
            (
                "2 projects could not be read: permission denied".to_owned(),
                vec!["project-04", "project-05"],
            ),
            (
                "Pull requests for project-01 could not be read: \
                     gh is not signed in to github.example.com"
                    .to_owned(),
                vec!["project-01"],
            ),
            (
                "project-02 could not be read: not a git repository".to_owned(),
                vec!["project-02"],
            ),
            (
                "Linear tickets could not be looked up: no Linear API key".to_owned(),
                vec![],
            ),
        ],
    );
    let mut state = State::default();
    connected(&mut state, 1, board);
    assert_eq!(
        texts(state.unread(None).unwrap()),
        [
            format!("Pull requests may be out of date: {RATE_LIMIT}"),
            "· +4 more".to_owned(),
        ],
    );
    // Every problem, its reason and its projects, once each.
    state.update(Action::Problems(true));
    let details = problems_of(&state)
        .iter()
        .flat_map(|problem| texts(problem_details(problem)))
        .collect::<Vec<_>>();
    assert_eq!(
        details
            .iter()
            .filter(|text| text.contains("project-02"))
            .count(),
        2,
        "{details:?}"
    );
    assert!(details.contains(&"Out of date: project-03, project-04, project-05".to_owned()));
    assert!(details.contains(&"No pull requests yet: project-00, project-02".to_owned()));
}

fn problems_of(state: &State) -> Vec<Problem<'_>> {
    problems(state.board.as_ref().unwrap(), None)
}

#[test]
fn a_lone_problem_names_its_project_and_a_scope_shows_only_its_own() {
    let limited = rate_limited(3);
    let scope = limited.projects[1].repository.clone();
    let mut state = State::default();
    connected(&mut state, 1, limited);
    // Still a button: its details hold the whole reason, however narrow.
    assert_eq!(
        texts(state.unread(Some(&scope)).unwrap()),
        [format!(
            "Pull requests for project-01 could not be read: {RATE_LIMIT}"
        ),],
    );
}

#[test]
fn in_a_narrow_window_the_count_keeps_its_room() {
    let mut state = State::default();
    connected(&mut state, 1, rate_limited(16));
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::Lost("the daemon closed the socket".into()),
    ));
    let laid_out = laid_out(state.unread(None).unwrap(), 400.0);
    let bounds = |wanted: &str| {
        laid_out
            .iter()
            .find(|(text, _)| text == wanted)
            .unwrap_or_else(|| panic!("{wanted} is drawn: {laid_out:?}"))
            .1
    };
    let count = bounds("· 16 projects");
    assert!(
        count.width > 0.0 && count.x + count.width <= 400.0,
        "{count:?} in {laid_out:?}"
    );
    // The summary fades in what is left.
    let summary = bounds(&format!("Pull requests may be out of date: {RATE_LIMIT}"));
    assert!(summary.width > 0.0, "{laid_out:?}");

    // Disconnection is shown as a dedicated stale notice beneath the problems
    // so it keeps full width and Try again without crowding the count.
    let health = crate::daemon_health::State::default();
    let notice: Vec<String> = self::laid_out(state.stale(false, &health).unwrap(), 400.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(
        notice
            .iter()
            .any(|text| text.contains("the daemon closed the socket")),
        "stale notice should surface the disconnect reason: {notice:?}"
    );
    assert!(
        notice.iter().any(|text| text == "Try again"),
        "stale notice should offer Try again: {notice:?}"
    );
}

#[test]
fn the_details_close_when_nothing_is_left_to_detail() {
    let mut state = State::default();
    connected(&mut state, 1, rate_limited(4));
    state.update(Action::Problems(true));
    // Still a problem: the open details follow the board.
    watched(&mut state, 2, rate_limited(3));
    assert!(state.problems_open);
    // Read again: nothing to show, so nothing reopens by itself later.
    watched(&mut state, 3, board(vec![item("main", "project-00")]));
    assert!(!state.problems_open);
    watched(&mut state, 4, rate_limited(4));
    assert!(state.unread(None).is_some());
    assert!(!state.problems_open);
    // Closing the pane closes them.
    state.update(Action::Problems(true));
    state.reset();
    assert!(!state.problems_open);
}

#[test]
fn an_older_board_never_replaces_a_newer_one() {
    let mut state = State::default();
    connected(&mut state, 2, board(vec![item("new", "cagents")]));
    watched(&mut state, 1, board(vec![item("old", "cagents")]));
    assert_eq!(shown(&state), ["new"]);
    // A new daemon starts its revisions over, whether or not this pane
    // saw the old connection fail.
    connected(
        &mut state,
        1,
        board(vec![item("stale reconnect", "cagents")]),
    );
    assert_eq!(shown(&state), ["new"]);
    let mut restarted = version(1);
    Arc::make_mut(&mut restarted.daemon).turn = Some(crate::model::DaemonTurn::FIRST);
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::Board {
            version: restarted,
            board: board(vec![item("restarted", "cagents")]),
            first: true,
        },
    ));
    assert_eq!(shown(&state), ["restarted"]);
}

#[cfg(unix)]
#[test]
fn non_utf8_branch_copy_is_disabled_without_affecting_the_literal_label() {
    let mut invalid = item(r"legacy-\xFF", "cagents");
    invalid.key = ItemKey::Branch(":6c65676163792dff".into());
    assert!(copy_branch(&invalid).is_none());

    let literal = item("legacy-\u{fffd}", "cagents");
    assert!(matches!(
        copy_branch(&literal),
        Some(name) if name == "legacy-\u{fffd}"
    ));

    invalid.key = ItemKey::Branch(":6c65676163792dff:second-checkout".into());
    assert!(copy_branch(&invalid).is_none());

    let worktree_path = PathBuf::from("/repos/cagents/.worktrees/legacy-raw");
    invalid.worktree = Some(crate::work::Worktree {
        path: worktree_path.clone(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    let mut state = State::default();
    watched(&mut state, 1, board(vec![invalid.clone(), literal]));
    let effect = state.update(Action::OpenDestination(
        CardRef::of(&invalid),
        Destination::Worktree(worktree_path.clone()),
    ));
    assert!(matches!(
        effect,
        Some(Effect::OpenWorktree { project, path })
            if project == invalid.project && path == worktree_path
    ));
}

#[test]
fn stale_work_actions_cannot_retarget_a_destination_or_reopened_pane() {
    let mut state = State::default();
    let mut a = item("fix", "app");
    let b = item("docs", "docs");
    let old_path = PathBuf::from("/repos/old");
    a.worktree = Some(crate::work::Worktree {
        path: old_path.clone(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    let card = CardRef::of(&a);
    let original = board(vec![a.clone(), b.clone()]);
    connected(&mut state, 1, original.clone());
    let generation = state.watch_generation();
    a.worktree.as_mut().unwrap().path = "/repos/replacement".into();
    watched(&mut state, 2, board(vec![a, b.clone()]));
    assert!(
        state
            .update(Action::OpenDestination(
                card,
                Destination::Worktree(old_path)
            ))
            .is_none()
    );
    state.reset();
    connected(&mut state, 1, board(vec![b]));
    state.update(Action::Watched(
        generation,
        Watch::Board {
            version: version(100),
            board: original,
            first: true,
        },
    ));
    assert_eq!(shown(&state), ["docs"]);
}

/// What became of a pull request's problems is known of that one alone,
/// while it is open, and only from the watch in use.
#[test]
fn what_became_of_its_problems_is_known_of_an_open_pull_request() {
    let mut card = item("fix/login", "redact");
    card.worktree = Some(crate::work::Worktree {
        path: PathBuf::from("/repos/redact/.worktrees/login"),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    card.pull_request = Some(PullRequest {
        number: 42,
        title: "Fix login redirect".into(),
        url: "https://github.com/o/redact/pull/42".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: true,
        checks: None,
        review: None,
        updated_at: String::new(),
        read: None,
        size: None,
        created_at: None,
        mergeable: None,
    });
    let mut other = card.clone();
    other.project = PathBuf::from("/repos/atlas/.git");
    let mut state = State::default();
    connected(&mut state, 1, board(vec![card.clone(), other.clone()]));
    let told = |state: &mut State, became: SendBack| {
        state.update(Action::Watched(
            state.watch_generation(),
            Watch::SentBack(vec![SentBack {
                project: PathBuf::from("/repos/redact/.git"),
                number: 42,
                state: became,
            }]),
        ));
    };

    told(&mut state, SendBack::Sent);
    assert!(matches!(state.sent_back(&card), Some(SendBack::Sent)));
    assert!(state.sent_back(&other).is_none(), "another project's #42");
    told(&mut state, SendBack::AgentClosed);
    assert!(matches!(
        state.sent_back(&card),
        Some(SendBack::AgentClosed)
    ));

    let mut merged = card.clone();
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    assert!(state.sent_back(&merged).is_none());

    let stale = state.watch_generation();
    state.reconnect();
    state.update(Action::Watched(stale, Watch::SentBack(Vec::new())));
    assert!(
        state.sent_back(&card).is_some(),
        "an old watch says nothing"
    );
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::SentBack(Vec::new()),
    ));
    assert!(state.sent_back(&card).is_none());
}

fn terminal(id: u128) -> TerminalId {
    TerminalId::from_uuid(uuid::Uuid::from_u128(id))
}

fn session(
    id: u128,
    provider: Option<crate::agent::Provider>,
    state: ActivityState,
) -> crate::work::Session {
    crate::work::Session {
        id: terminal(id),
        provider,
        title: None,
        state,
        background: None,
        standing: None,
    }
}

/// An agent whose build still runs is not idle: what it does names the
/// command.
#[test]
fn a_card_says_which_command_its_agent_left_running() {
    use crate::agent::background::{Background, Task, Tasks};
    let agent = |command: &str, state| crate::work::Session {
        background: Some(Background {
            tasks: Tasks::new([Task::new(None, command, true)]),
            ..Default::default()
        }),
        ..session(1, Some(crate::agent::Provider::Claude), state)
    };
    let build = agent("cargo build", ActivityState::Background);
    assert_eq!(
        session_state(&build, 0),
        "Waiting for a background command: cargo build"
    );
    let server = agent("npm run dev", ActivityState::LeftRunning);
    assert_eq!(
        session_state(&server, 0),
        "A background command is still running: npm run dev"
    );
}

/// An agent that stopped is not idle, and a shell is not an idle agent. The
/// one most in need of the user comes first.
#[test]
fn a_card_says_that_its_agent_stopped() {
    use crate::agent::{
        Provider,
        standing::{Failure, Standing},
    };
    let agent = |id, state, standing| crate::work::Session {
        standing: Some(standing),
        ..session(id, Some(Provider::Claude), state)
    };
    let failed = agent(1, ActivityState::Idle, Standing::Failed(Failure::Crashed));
    let left_running = agent(
        8,
        ActivityState::LeftRunning,
        Standing::Failed(Failure::Failed),
    );
    let limited = agent(2, ActivityState::Working, Standing::Limited);
    let working = agent(3, ActivityState::Working, Standing::Working);
    for (session, words) in [
        (&failed, "Crashed"),
        (&left_running, "Failed"),
        (&limited, "Out of usage"),
        (&working, "Working"),
        (
            &agent(4, ActivityState::Working, Standing::Stopping),
            "Stopping",
        ),
        (
            &agent(5, ActivityState::Idle, Standing::NotConnected),
            "Not connected",
        ),
        (
            &session(6, Some(Provider::Claude), ActivityState::Unknown),
            "Running",
        ),
        (
            &session(7, Some(Provider::Claude), ActivityState::Idle),
            "Idle",
        ),
        (&session(8, None, ActivityState::Unknown), "No agent seen"),
        // One this build has no name for still says what it does.
        (&session(9, None, ActivityState::Working), "Working"),
    ] {
        assert_eq!(session_state(session, 0), words);
    }

    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.sessions = vec![limited, failed];
    card.sessions.insert(0, working);
    assert_eq!(
        urgent_sessions(&card)
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        [terminal(1), terminal(2), terminal(3)]
    );
    connected(&mut state, 1, board(vec![card.clone()]));
    assert!(
        state
            .sessions_tip(&card)
            .starts_with("Claude Code 1: Crashed\n"),
        "{}",
        state.sessions_tip(&card)
    );
}

/// A checkout whose HEAD is detached is called by its folder, which says
/// what it is for.
#[test]
fn a_detached_checkout_is_called_by_its_folder() {
    let path = PathBuf::from("/repos/atlas/.worktrees/pr-207-review");
    let mut card = item("unused", "atlas");
    card.key = ItemKey::Worktree(path.clone());
    card.branch = None;
    card.worktree = Some(crate::work::Worktree {
        path,
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    assert_eq!(name(&card), "pr-207-review");
    // The primary checkout's folder is the project's name, which would
    // read as the project rather than a detached checkout.
    card.worktree.as_mut().unwrap().primary = true;
    assert_eq!(name(&card), "Detached HEAD");
}

/// A pull request's state, checks and review hold only while its project's
/// last successful poll vouches for them, by the rule the sidebar and the
/// chat's links follow; after that its state is said with when GitHub last
/// confirmed it.
#[test]
fn a_cards_pull_request_state_lapses_with_its_projects_last_poll() {
    use crate::sidebar::WorktreePullRequestState;
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.pull_request = Some(PullRequest {
        number: 212,
        title: "Rank search results by recency".into(),
        url: "https://github.com/o/atlas/pull/212".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: true,
        checks: Some(crate::work::Checks {
            failed: 1,
            ..Default::default()
        }),
        review: None,
        updated_at: String::new(),
        read: None,
        size: None,
        created_at: None,
        mergeable: None,
    });
    let mut synced = (*board(vec![card.clone()])).clone();
    synced.projects[0].forge = Forge::Synced {
        at_unix_ms: 1_000,
        error: Some("gh: HTTP 502".into()),
    };
    connected(&mut state, 1, Arc::new(synced));
    let lapse = WorktreePullRequestState::Open.holds_until(Some(1_000));

    let known = WorktreePullRequestState::Open;
    assert_eq!(state.hold_pull_requests(2_000), Some(lapse));
    let (holds, evidence) = state.card_holds(&CardRef::of(&card), &card);
    assert!(holds.shows(known) && evidence.shows(known));
    assert_eq!(
        pull_request_words_in_sentence(known, holds),
        "open pull request"
    );

    assert_eq!(state.hold_pull_requests(lapse), None);
    let (holds, evidence) = state.card_holds(&CardRef::of(&card), &card);
    assert!(!holds.shows(known) && !evidence.shows(known));
    let words = pull_request_words_in_sentence(known, holds);
    assert!(words.contains("open as of "), "{words}");
}

#[test]
fn cached_branch_lookup_is_not_extended_by_project_sync_but_same_credential_observation_extends_state_only()
 {
    use crate::pull_request_observations::Observations;
    use crate::sidebar::WorktreePullRequestState;
    use crate::work::Read;

    let mut state = State::default();
    let mut card = item("feat/other", "atlas");
    let first_read = 1_000;
    let later_sync = 10_000;
    let first_lapse = WorktreePullRequestState::Open.holds_until(Some(first_read));
    let later_lapse = WorktreePullRequestState::Open.holds_until(Some(later_sync));
    let pr = PullRequest {
        number: 213,
        title: "External author PR".into(),
        url: "https://github.com/o/atlas/pull/213".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: true,
        checks: Some(crate::work::Checks {
            failed: 1,
            ..Default::default()
        }),
        review: Some(crate::work::Review::Approved),
        updated_at: "2026-12-01T00:00:01Z".into(),
        read: Some(Read::new("me", first_read)),
        size: None,
        created_at: None,
        mergeable: None,
    };
    card.pull_request = Some(pr.clone());
    let mut synced = (*board(vec![card.clone()])).clone();
    synced.projects[0].forge = Forge::Synced {
        at_unix_ms: later_sync,
        error: None,
    };
    connected(&mut state, 1, Arc::new(synced));

    // A later Forge::Synced that reused a cached branch lookup must not extend
    // this card's hold past its own `Read`.
    assert_eq!(
        state.hold_pull_requests(first_read + 500),
        Some(first_lapse)
    );
    assert_eq!(state.hold_pull_requests(first_lapse), None);
    assert!(!state.holds(&card).shows(WorktreePullRequestState::Open));

    // A newer observation under different credentials must not extend it either.
    let mut wrong_account = Observations::default();
    let mut other_pr = pr.clone();
    other_pr.read = Some(Read::new("other", later_sync));
    wrong_account.take_board(&Board {
        generated_at_unix_ms: later_sync,
        stale_after_days: 7,
        projects: Vec::new(),
        items: vec![Item {
            pull_request: Some(other_pr),
            ..card.clone()
        }],
        linear_unavailable: None,
    });
    state.show_pull_requests(&Arc::new(wrong_account));
    assert_eq!(state.hold_pull_requests(first_lapse), None);
    assert!(!state.holds(&card).shows(WorktreePullRequestState::Open));

    // A newer read under the same credentials with an unchanged lifecycle
    // extends the state hold while checks and review remain expired on the
    // board's own evidence timestamp.
    let mut same_account = Observations::default();
    let mut refreshed = pr;
    refreshed.read = Some(Read::new("me", later_sync));
    assert!(same_account.take_board(&Board {
        generated_at_unix_ms: later_sync,
        stale_after_days: 7,
        projects: Vec::new(),
        items: vec![Item {
            pull_request: Some(refreshed),
            ..card.clone()
        }],
        linear_unavailable: None,
    }));
    state.show_pull_requests(&Arc::new(same_account));
    assert_eq!(state.hold_pull_requests(first_lapse), Some(later_lapse));
    assert!(state.holds(&card).shows(WorktreePullRequestState::Open));
    assert!(
        !state
            .card_holds(&CardRef::of(&card), &card)
            .1
            .shows(WorktreePullRequestState::Open),
        "checks and review must stay tied to the board's own evidence"
    );
    assert_eq!(state.hold_pull_requests(later_lapse), None);
    assert!(!state.holds(&card).shows(WorktreePullRequestState::Open));
}

/// The agents of a piece of work are listed with the one most in need of the
/// user first, each with what it is doing.
#[test]
fn the_agents_of_a_piece_of_work_are_listed_by_how_much_they_need_the_user() {
    use crate::agent::Provider;
    let state = State::default();
    let mut card = item("feat/search", "atlas");
    card.sessions = vec![
        session(1, Some(Provider::Claude), ActivityState::Working),
        session(2, Some(Provider::Claude), ActivityState::Idle),
        session(3, Some(Provider::Claude), ActivityState::Question),
        session(4, Some(Provider::Claude), ActivityState::Approval),
    ];
    card.sessions[3].title = Some("Run the tests".into());
    assert_eq!(
        urgent_sessions(&card)
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        [terminal(4), terminal(3), terminal(1), terminal(2)]
    );
    assert_eq!(
        state.sessions_tip(&card),
        "Run the tests · Claude Code: Waiting for your permission\n\
         Claude Code 3: Waiting for your answer\n\
         Claude Code 1: Working\n\
         Claude Code 2: Idle"
    );
}

/// Untitled agents are told apart by the channel the window shows them
/// in, and namesakes in one channel, or in none, are numbered in their
/// panes' order. A titled session keeps its title.
#[test]
fn untitled_agents_are_named_by_their_channel_and_numbered_among_namesakes() {
    use crate::agent::Provider;
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.sessions = vec![
        session(1, Some(Provider::Claude), ActivityState::Working),
        session(2, Some(Provider::Claude), ActivityState::Question),
        session(3, Some(Provider::Codex), ActivityState::Idle),
        session(4, Some(Provider::Claude), ActivityState::Idle),
        session(5, Some(Provider::Claude), ActivityState::Idle),
        session(6, None, ActivityState::Unknown),
        session(7, Some(Provider::Claude), ActivityState::Idle),
    ];
    card.sessions[6].title = Some("Run the tests".into());
    let place = |channel: &str, position| SessionPlace {
        channel: channel.into(),
        position,
    };
    state.place_sessions(HashMap::from([
        (terminal(1), place("Release notes", 2)),
        (terminal(2), place("Release notes", 0)),
        (terminal(3), place("Release notes", 1)),
        (terminal(6), place("Release notes", 3)),
        (terminal(7), place("Release notes", 4)),
    ]));
    connected(&mut state, 1, board(vec![card.clone()]));
    assert_eq!(
        state.untitled_session_names(&card),
        HashMap::from([
            (terminal(1), "Claude Code 2 in Release notes".into()),
            (terminal(2), "Claude Code 1 in Release notes".into()),
            (terminal(3), "Codex in Release notes".into()),
            // Open in no channel of this window.
            (terminal(4), "Claude Code 1".into()),
            (terminal(5), "Claude Code 2".into()),
            (terminal(6), "Terminal in Release notes".into()),
        ])
    );
    // The one asking comes first, by that name.
    assert!(
        state
            .sessions_tip(&card)
            .starts_with("Claude Code 1 in Release notes: Waiting for your answer\n"),
        "{}",
        state.sessions_tip(&card)
    );
    // Alone in its channel, an agent needs no number.
    card.sessions.truncate(1);
    assert_eq!(
        state.untitled_session_names(&card),
        HashMap::from([(terminal(1), "Claude Code in Release notes".into())])
    );
    // A channel named after the card's branch would only repeat the
    // card, so its agents are numbered with those open in no channel.
    card.sessions = vec![
        session(1, Some(Provider::Claude), ActivityState::Working),
        session(2, Some(Provider::Claude), ActivityState::Idle),
        session(3, Some(Provider::Claude), ActivityState::Idle),
    ];
    state.place_sessions(HashMap::from([
        (terminal(1), place("feat/search", 1)),
        (terminal(2), place("feat/search", 0)),
    ]));
    assert_eq!(
        state.untitled_session_names(&card),
        HashMap::from([
            (terminal(1), "Claude Code 2".into()),
            (terminal(2), "Claude Code 1".into()),
            (terminal(3), "Claude Code 3".into()),
        ])
    );
}

#[test]
fn untitled_agents_skip_names_used_as_session_titles() {
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.sessions = (1..=7)
        .map(|id| {
            session(
                id,
                Some(crate::agent::Provider::Claude),
                ActivityState::Idle,
            )
        })
        .collect();
    for (session, title) in card.sessions[2..].iter_mut().zip([
        "Claude Code",
        "Claude Code 1",
        "Claude Code 1",
        "Claude Code in Release notes",
        "Claude Code 1 in Release notes",
    ]) {
        session.title = Some(title.into());
    }
    state.place_sessions(HashMap::from([(
        terminal(2),
        SessionPlace {
            channel: "Release notes".into(),
            position: 0,
        },
    )]));
    let names = state.untitled_session_names(&card);
    assert_eq!(
        card.sessions
            .iter()
            .map(|session| name_of(&names, session))
            .collect::<Vec<_>>(),
        [
            "Claude Code 2",
            "Claude Code 2 in Release notes",
            "Claude Code",
            "Claude Code 1",
            "Claude Code 1",
            "Claude Code in Release notes",
            "Claude Code 1 in Release notes",
        ]
    );
}

#[test]
fn an_age_reads_inside_a_sentence() {
    let minute = 60_000;
    assert_eq!(ago(10 * minute, 10 * minute - 1_000), "just now");
    assert_eq!(ago(10 * minute, 5 * minute), "5 min ago");
    assert_eq!(ago(3 * 60 * minute, 0), "—");
}

/// Escape returns the keyboard to the control that opened the problems.
#[test]
fn dismissing_a_popover_returns_to_what_opened_it() {
    let mut state = State::default();
    connected(&mut state, 1, rate_limited(4));
    let opener = widget::Id::new(PROBLEMS_CONTROL_ID);
    state.update(Action::Problems(true));
    assert!(matches!(
        state.update(Action::Dismiss(opener.clone())),
        Some(Effect::ReturnFocus(to)) if to == opener
    ));
    assert!(!state.problems_open);
    assert!(
        state.update(Action::Dismiss(opener)).is_none(),
        "nothing open, nothing to return from"
    );
}

#[test]
fn failed_and_stale_work_board_defer_to_daemon_health_outage_and_offer_retry_otherwise() {
    let healthy = crate::daemon_health::State::Responsive;
    let outage = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };
    let transport_error = "Couldn't view candidates.\nI/O error while transferring IPC frame: Connection reset by peer (os error 104)";
    let other_error = "Work board snapshot rejected";

    // 1. Empty board failed with a daemon transport error defers to the bottom
    // daemon banner when daemon_health is unavailable, omitting raw socket
    // details and a duplicate Try again button.
    let mut empty = State::default();
    let generation = empty.watch_generation();
    empty.update(Action::Watched(
        generation,
        Watch::Lost(transport_error.into()),
    ));

    let outage_texts: Vec<String> = laid_out(empty.waiting(false, &outage), 600.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(
        outage_texts
            .iter()
            .any(|text| text.contains("Updates resume automatically once cagents reconnects.")),
        "{outage_texts:?}"
    );
    assert!(
        !outage_texts.iter().any(|text| text == "Try again"),
        "outage defers recovery to the daemon banner: {outage_texts:?}"
    );

    // Non-outage failure shows the error and Try again; clicking Retry bumps
    // watch_generation, shows "Trying again…", and ignores stale Lost messages
    // from the dropped previous generation.
    empty.update(Action::Watched(generation, Watch::Lost(other_error.into())));
    let failed_texts: Vec<String> = laid_out(empty.waiting(false, &healthy), 600.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(failed_texts.iter().any(|text| text.contains(other_error)));
    assert!(failed_texts.iter().any(|text| text == "Try again"));

    empty.update(Action::Retry);
    assert_eq!(empty.watch_generation(), generation + 1);
    let trying_texts: Vec<String> = laid_out(empty.waiting(false, &healthy), 600.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(trying_texts.iter().any(|text| text == "Trying again…"));

    // A stale Lost from the previous generation is ignored and does not clear retrying.
    empty.update(Action::Watched(generation, Watch::Lost("stale EOF".into())));
    assert!(empty.retrying);

    // A Lost from the new generation clears retrying back to Try again.
    empty.update(Action::Watched(
        generation + 1,
        Watch::Lost(other_error.into()),
    ));
    assert!(!empty.retrying);

    // 2. Loaded board preserves all cards on disconnect and shows stale age;
    // defers to daemon banner on outage, offers Try again otherwise.
    let mut loaded = State::default();
    connected(&mut loaded, 1, board(vec![item("fix", "cagents")]));
    assert!(loaded.last_read_ms.is_some());
    let loaded_gen = loaded.watch_generation();
    loaded.update(Action::Watched(
        loaded_gen,
        Watch::Lost(transport_error.into()),
    ));
    assert!(loaded.board.is_some(), "last good board is preserved");

    let stale_outage: Vec<String> = laid_out(loaded.stale(false, &outage).unwrap(), 700.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(
        stale_outage
            .iter()
            .any(|text| text.contains("Showing the candidates last read")),
        "{stale_outage:?}"
    );
    assert!(
        stale_outage
            .iter()
            .any(|text| text.contains("Updates resume once cagents reconnects.")),
        "{stale_outage:?}"
    );
    assert!(!stale_outage.iter().any(|text| text == "Try again"));

    // Modal open blocks Try again action without crashing.
    loaded.update(Action::Watched(loaded_gen, Watch::Lost(other_error.into())));
    assert!(matches!(
        loaded.retry_control(true),
        crate::live_read::Retry::Blocked
    ));
    assert!(matches!(
        loaded.retry_control(false),
        crate::live_read::Retry::Ready(Action::Retry)
    ));

    // Detaching (e.g. hidden/unfocused/asleep) clears watch_live so a failed
    // reconnect preserves the older last_read_ms instead of resetting it to now.
    let mut detached = State::default();
    connected(&mut detached, 1, board(vec![item("fix", "cagents")]));
    let three_hours_ago = crate::live_read::now_ms().saturating_sub(3 * 60 * 60 * 1_000);
    detached.last_read_ms = Some(three_hours_ago);
    detached.watch_detached();
    let detached_gen = detached.watch_generation();
    detached.update(Action::Watched(
        detached_gen,
        Watch::Lost(other_error.into()),
    ));
    assert_eq!(
        detached.last_read_ms,
        Some(three_hours_ago),
        "failed reconnect after detach must preserve the older last_read_ms"
    );
}
