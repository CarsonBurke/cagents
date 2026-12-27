use super::*;
use crate::sidebar::AttentionState;
use crate::work::{Comparison, Dirty, Project, PullRequest};

/// Keyboard focus rings a card and leaves its fill alone, so the card
/// the keyboard is on never looks like the one under the pointer, and
/// a focused card whose menu is open still shows both (#3660).
#[test]
fn a_focused_card_is_ringed_not_lifted() {
    for theme in [cosmic::Theme::dark(), cosmic::Theme::light()] {
        for selected in [false, true] {
            let cosmic::theme::Button::Custom {
                active,
                hovered,
                pressed,
                ..
            } = card_style(selected)
            else {
                panic!("a custom style");
            };
            let resting = active(false, &theme);
            let focused = active(true, &theme);
            let hovered_card = hovered(false, &theme);
            assert_eq!(resting.outline_width, 0.0);
            assert!(focused.outline_width > 0.0, "selected: {selected}");
            assert_eq!(focused.outline_color, design::focus_edge(&theme));
            assert_ne!(focused.outline_color, design::accent_color(&theme));
            assert_ne!(resting.border_color, design::accent_color(&theme));
            assert_eq!(focused.background, resting.background);
            assert_eq!(hovered_card.outline_width, 0.0);
            if !selected {
                assert_ne!(focused.background, hovered_card.background);
            }
            let both = hovered(true, &theme);
            assert_eq!(both.background, hovered_card.background);
            assert!(both.outline_width > 0.0);
            let pressed_focused = pressed(true, &theme);
            assert_eq!(pressed_focused.background, hovered_card.background);
            assert!(pressed_focused.outline_width > 0.0);
            // An open menu's neutral border stays under the focus edge.
            assert_eq!(focused.border_color, resting.border_color);
        }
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

    let texts = texts(state.status().unwrap());
    assert_eq!(
        texts,
        [
            "16 cards".to_owned(),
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
        texts(state.status().unwrap())[1..],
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
    problems(state.board.as_ref().unwrap(), state.scope.as_deref())
}

#[test]
fn a_lone_problem_names_its_project_and_a_scope_shows_only_its_own() {
    let limited = rate_limited(3);
    let scope = limited.projects[1].repository.clone();
    let mut state = State::default();
    connected(&mut state, 1, limited);
    state.update(Action::Scope(Some(scope)));
    // Still a button: its details hold the whole reason, however narrow.
    assert_eq!(
        texts(state.status().unwrap()),
        [
            "1 card".to_owned(),
            format!("Pull requests for project-01 could not be read: {RATE_LIMIT}"),
        ],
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
    let laid_out = laid_out(state.status().unwrap(), 400.0);
    let bounds = |wanted: &str| {
        laid_out
            .iter()
            .find(|(text, _)| text == wanted)
            .unwrap_or_else(|| panic!("{wanted} is drawn: {laid_out:?}"))
            .1
    };
    for fixed in ["16 cards", "· 16 projects"] {
        let fixed = bounds(fixed);
        assert!(
            fixed.width > 0.0 && fixed.x + fixed.width <= 400.0,
            "{fixed:?} in {laid_out:?}"
        );
    }
    // The summary fades in what is left.
    let summary = bounds(&format!("Pull requests may be out of date: {RATE_LIMIT}"));
    assert!(summary.width > 0.0, "{laid_out:?}");

    // Disconnection is shown as a dedicated stale notice beneath the status row
    // so it keeps full width and Try again without crowding the count.
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::default();
    let header_texts: Vec<String> = self::laid_out(state.header(false, &shortcuts, &health), 400.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(
        header_texts
            .iter()
            .any(|text| text.contains("the daemon closed the socket")),
        "stale notice should surface the disconnect reason: {header_texts:?}"
    );
    assert!(
        header_texts.iter().any(|text| text == "Try again"),
        "stale notice should offer Try again: {header_texts:?}"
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
    assert!(state.status().is_some());
    assert!(!state.problems_open);
    // Choosing a project, another layout or closing the pane closes them.
    for leave in [Action::Scope(None), Action::Layout(Layout::List)] {
        state.update(Action::Problems(true));
        state.update(leave);
        assert!(!state.problems_open);
    }
    state.update(Action::Problems(true));
    state.reset();
    assert!(!state.problems_open);
}

#[test]
fn an_older_board_never_replaces_a_newer_one() {
    let mut state = State::default();
    connected(&mut state, 2, board(vec![item("new", "cagents")]));
    watched(&mut state, 1, board(vec![item("old", "cagents")]));
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["new"]
    );
    // A new daemon starts its revisions over, whether or not this pane
    // saw the old connection fail.
    connected(
        &mut state,
        1,
        board(vec![item("stale reconnect", "cagents")]),
    );
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["new"]
    );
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
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["restarted"]
    );
}

#[test]
fn scope_and_query_filter_cards_and_a_closed_project_leaves_scope() {
    let mut state = State::default();
    let mut reviewed = item("fix/login", "redact");
    reviewed.pull_request = Some(PullRequest {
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
    watched(
        &mut state,
        1,
        board(vec![item("feat/board", "cagents"), reviewed]),
    );
    state.update(Action::Filter(SearchEvent::Input("REDIRECT".into())));
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["fix/login"]
    );
    state.update(Action::Filter(SearchEvent::Input("#42".into())));
    assert_eq!(state.visible().count(), 1);
    state.update(Action::Filter(SearchEvent::Input(String::new())));
    state.update(Action::Scope(Some(PathBuf::from("/repos/cagents/.git"))));
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["feat/board"]
    );
    watched(&mut state, 2, board(vec![item("fix/login", "redact")]));
    assert_eq!(state.scope, None);
}

/// A lane whose cards the filter hides says that none match, never that there
/// is no such work.
#[test]
fn a_filtered_lane_does_not_claim_there_is_no_such_work() {
    let mut state = State::default();
    let mut review = item("feat/board", "cagents");
    review.column = Column::InReview;
    connected(
        &mut state,
        1,
        board(vec![review, item("fix/login", "cagents")]),
    );
    let drawn = |state: &State| texts(state.board_view(1600.0));
    let says = |drawn: &[String], text: &str| drawn.iter().any(|drawn| drawn == text);
    let unfiltered = drawn(&state);
    assert!(says(&unfiltered, empty_lane(Column::Stale)));
    assert!(!says(&unfiltered, "No matches"));

    state.update(Action::Filter(SearchEvent::Input("login".into())));
    let some = drawn(&state);
    assert_eq!(
        some.iter().filter(|text| *text == "No matches").count(),
        Column::ALL.len() - 1,
        "{some:?}"
    );
    for column in Column::ALL {
        assert!(!says(&some, empty_lane(column)), "{some:?}");
    }

    state.update(Action::Filter(SearchEvent::Input("nowhere".into())));
    let none = drawn(&state);
    assert!(says(&none, "No cards match"), "{none:?}");
    assert!(!says(&none, "No matches"), "{none:?}");
}

/// Each focusable control the header lays out `width` wide, by id.
fn header_controls(state: &State, width: f32) -> HashMap<String, iced::Rectangle> {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    crate::ui_controls::accessibility_probe::focusable_bounds(
        state.header(false, &shortcuts, &health),
        width,
        &[FILTER_ID, FILTER_TOGGLE_ID, SCOPE_CONTROL_ID],
    )
}

#[test]
fn the_card_filter_opens_from_its_button_and_folds_away_only_when_empty() {
    let focuses = |effect: Option<Effect>, name: &'static str| matches!(effect, Some(Effect::Focus(id)) if id == widget::Id::new(name));
    let mut state = State::default();
    // Before there are cards, the shortcut is as inert as the button.
    assert!(state.update(Action::Filter(SearchEvent::Open)).is_none());
    assert!(!state.filter_shown());
    watched(
        &mut state,
        1,
        board(vec![
            item("feat/board", "cagents"),
            item("fix/login", "redact"),
        ]),
    );
    // At rest it is a button, not a field taking the header's room.
    let controls = header_controls(&state, 1200.0);
    assert!(controls.contains_key(FILTER_TOGGLE_ID));
    assert!(!controls.contains_key(FILTER_ID));

    // Opening it gives the field the keyboard; leaving it empty folds it.
    assert!(focuses(
        state.update(Action::Filter(SearchEvent::Open)),
        FILTER_ID
    ));
    let controls = header_controls(&state, 1200.0);
    assert!(controls.contains_key(FILTER_ID));
    assert!(!controls.contains_key(FILTER_TOGGLE_ID));
    assert!(state.update(Action::Filter(SearchEvent::Left)).is_none());
    assert!(!header_controls(&state, 1200.0).contains_key(FILTER_ID));

    // Text keeps it open after the keyboard leaves, so a filter hiding
    // cards never hides itself.
    state.update(Action::Filter(SearchEvent::Open));
    state.update(Action::Filter(SearchEvent::Input("login".into())));
    state.update(Action::Filter(SearchEvent::Left));
    assert!(header_controls(&state, 1200.0).contains_key(FILTER_ID));
    assert_eq!(
        state.visible().map(Item::label).collect::<Vec<_>>(),
        ["fix/login"]
    );
    // Emptied by its clear control, it stays open and takes the
    // keyboard, so the control does not vanish from under the pointer
    // with the focus.
    assert!(focuses(
        state.update(Action::Filter(SearchEvent::Clear)),
        FILTER_ID
    ));
    assert!(state.filter.query().is_empty());
    assert!(header_controls(&state, 1200.0).contains_key(FILTER_ID));
    state.update(Action::Filter(SearchEvent::Left));
    assert!(header_controls(&state, 1200.0).contains_key(FILTER_TOGGLE_ID));

    // An empty field the checkouts replaced, with no blur to fold it, is
    // folded on the way back to the board.
    state.update(Action::Filter(SearchEvent::Open));
    state.update(Action::Layout(Layout::Worktrees));
    state.update(Action::Layout(Layout::Board));
    assert!(!state.filter_shown());
    state.update(Action::Filter(SearchEvent::Open));
    state.show(true);
    state.show(false);
    assert!(!state.filter_shown());

    // Escape clears and folds it, and the keyboard returns to its button.
    state.update(Action::Filter(SearchEvent::Open));
    state.update(Action::Filter(SearchEvent::Input("board".into())));
    assert!(focuses(
        state.update(Action::Filter(SearchEvent::Close)),
        FILTER_TOGGLE_ID
    ));
    assert!(state.filter.query().is_empty());
    assert_eq!(state.visible().count(), 2);
    assert!(header_controls(&state, 1200.0).contains_key(FILTER_TOGGLE_ID));
    // A second Escape, with nothing open, moves nothing.
    assert!(state.update(Action::Filter(SearchEvent::Close)).is_none());
}

/// Folded, the filter is a button that stays in the toolbar, after the
/// picker, down to the narrowest pane.
#[test]
fn the_folded_filter_stays_in_any_pane() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    for width in [1600.0, 720.0, 560.0, 540.0, 360.0] {
        let controls = header_controls(&state, width);
        let button = controls[FILTER_TOGGLE_ID];
        let picker = controls[SCOPE_CONTROL_ID];
        assert!(
            button.x >= picker.x + picker.width && button.x + button.width <= width,
            "{width}: the button stays in the pane after the picker: {button:?}"
        );
    }
}

/// #7925: in a pane beside a chat, the toolbar's controls wrap beneath
/// the title rather than run past the pane's edge.
#[test]
fn every_toolbar_control_stays_whole_inside_a_narrow_pane() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let health = crate::daemon_health::State::Responsive;
    let names = crate::ui_controls::accessibility_probe::assert_controls_whole(
        || state.header(false, &shortcuts, &health),
        1600.0,
        &[720.0, 360.0, 285.0],
    );
    for expected in ["Choose project", "Board", "Candidates"] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }
}

#[test]
fn the_open_filter_takes_only_its_width_beside_the_picker_in_any_pane() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    state.update(Action::Filter(SearchEvent::Open));
    // Down to the narrowest pane a card is given.
    for width in [1600.0, 720.0, 540.0, 360.0] {
        let controls = header_controls(&state, width);
        let field = controls[FILTER_ID];
        let picker = controls[SCOPE_CONTROL_ID];
        assert!(
            field.width <= crate::ui_controls::search_toggle::WIDTH + 0.5,
            "{width}: the field stays a filter's width: {field:?}"
        );
        assert!(
            width < 540.0 || field.width >= 96.0,
            "{width}: the field keeps room to type in: {field:?}"
        );
        assert!(
            field.x >= picker.x + picker.width,
            "{width}: the field follows the picker: {field:?} {picker:?}"
        );
        assert!(
            field.x + field.width <= width,
            "{width}: the field stays in the pane: {field:?}"
        );
    }
    // Wide, it ends where the button it opened from ended.
    state.update(Action::Filter(SearchEvent::Left));
    let button = header_controls(&state, 1600.0)[FILTER_TOGGLE_ID];
    state.update(Action::Filter(SearchEvent::Open));
    let field = header_controls(&state, 1600.0)[FILTER_ID];
    assert!(
        (field.x + field.width - (button.x + button.width)).abs() < 0.5,
        "{field:?} ends where {button:?} did"
    );
}

/// The daemon sends each board newest activity first. While agents edit
/// two cards by turns, the cards hold still until a minute has passed
/// since they were sorted, or a card comes or goes.
#[test]
fn cards_hold_their_order_between_sorts() {
    const MINUTE: u64 = 60 * 1000;
    let at = |names: &[&str], now: u64| {
        let mut board = board(names.iter().map(|name| item(name, "cagents")).collect());
        Arc::make_mut(&mut board).generated_at_unix_ms = now;
        board
    };
    let shown = |state: &State| {
        state
            .visible()
            .map(|item| item.branch.clone().unwrap())
            .collect::<Vec<_>>()
    };
    let mut state = State::default();
    connected(&mut state, 1, at(&["a", "b"], 10 * MINUTE));
    assert_eq!(shown(&state), ["a", "b"]);
    watched(&mut state, 2, at(&["b", "a"], 10 * MINUTE + 1_000));
    assert_eq!(shown(&state), ["a", "b"], "held within the minute");
    // A pin changes the card in place, not the order.
    let card = CardRef::of(state.visible().next().unwrap());
    state.update(Action::Pin(card, Some(Column::Stale)));
    assert_eq!(shown(&state), ["a", "b"]);
    watched(&mut state, 3, at(&["b", "a"], 11 * MINUTE));
    assert_eq!(shown(&state), ["b", "a"], "sorted again after it");
    watched(&mut state, 4, at(&["a", "b"], 11 * MINUTE + 1_000));
    assert_eq!(shown(&state), ["b", "a"]);
    watched(&mut state, 5, at(&["c", "a", "b"], 11 * MINUTE + 2_000));
    assert_eq!(shown(&state), ["c", "a", "b"], "a new card sorts them");
}

#[test]
fn a_pin_moves_the_card_at_once_and_names_it_to_the_daemon() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    let card = CardRef::of(&state.board.as_ref().unwrap().items[0]);
    let effect = state.update(Action::Pin(card.clone(), Some(Column::Stale)));
    assert!(matches!(
        effect,
        Some(Effect::Pin { ref item, column: Some(Column::Stale), .. }) if item.storage_key() == "branch:feat/board"
    ));
    let shown = state.item(&card).unwrap();
    assert_eq!((shown.column, shown.pinned), (Column::Stale, true));
    state.update(Action::Pin(card.clone(), None));
    let shown = state.item(&card).unwrap();
    assert_eq!((shown.column, shown.pinned), (shown.derived, false));
}

/// The column a card is pinned to stays an ordinary choice in its menu:
/// choosing it closes the menu and asks the daemon for nothing.
#[test]
fn pinning_a_card_where_it_is_pinned_only_closes_its_menu() {
    let mut pinned = item("feat/board", "cagents");
    pinned.column = Column::Stale;
    pinned.pinned = true;
    let mut state = State::default();
    watched(&mut state, 1, board(vec![pinned]));
    let card = CardRef::of(&state.board.as_ref().unwrap().items[0]);
    state.update(Action::Menu(card.clone(), true));
    assert_eq!(state.menu.as_ref(), Some(&card));
    let effect = state.update(Action::Pin(card.clone(), Some(Column::Stale)));
    assert!(effect.is_none());
    assert!(state.menu.is_none());
    assert!(state.pins.is_empty());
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
    let effect = state.update(Action::Pin(CardRef::of(&invalid), Some(Column::Stale)));
    assert!(matches!(
        effect,
        Some(Effect::Pin { item, column: Some(Column::Stale), .. })
            if item.storage_key() == "branch::6c65676163792dff:second-checkout"
    ));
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
fn a_refused_pin_returns_the_card() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    let card = CardRef::of(&state.board.as_ref().unwrap().items[0]);
    let Some(Effect::Pin { ticket, .. }) =
        state.update(Action::Pin(card.clone(), Some(Column::Stale)))
    else {
        panic!("pin")
    };
    assert!(matches!(
        state.update(Action::Pinned(
            ticket,
            Err("the Work board store is unavailable".into()),
        )),
        Some(Effect::PinFailed(error)) if error == "the Work board store is unavailable"
    ));
    let shown = state.item(&card).unwrap();
    assert_eq!((shown.column, shown.pinned), (Column::InProgress, false));
}

#[test]
fn a_refused_pin_preserves_the_confirmed_pin_and_derived_state() {
    let mut state = State::default();
    let mut pinned = item("feat/board", "cagents");
    pinned.column = Column::Stale;
    pinned.pinned = true;
    watched(&mut state, 1, board(vec![pinned]));
    let confirmed = state.confirmed.clone().unwrap();
    let card = CardRef::of(&confirmed.items[0]);

    let Some(Effect::Pin { ticket, .. }) =
        state.update(Action::Pin(card.clone(), Some(Column::InReview)))
    else {
        panic!("pin")
    };
    let shown = state.item(&card).unwrap();
    assert_eq!(
        (shown.column, shown.pinned, shown.derived),
        (Column::InReview, true, Column::InProgress)
    );
    assert!(Arc::ptr_eq(state.confirmed.as_ref().unwrap(), &confirmed));
    let original = &confirmed.items[0];
    assert_eq!(
        (original.column, original.pinned, original.derived),
        (Column::Stale, true, Column::InProgress)
    );

    assert!(matches!(
        state.update(Action::Pinned(ticket, Err("Permission denied".into()))),
        Some(Effect::PinFailed(_))
    ));
    let shown = state.item(&card).unwrap();
    assert_eq!(
        (shown.column, shown.pinned, shown.derived),
        (Column::Stale, true, Column::InProgress)
    );
    assert!(Arc::ptr_eq(state.confirmed.as_ref().unwrap(), &confirmed));
    assert!(Arc::ptr_eq(state.board.as_ref().unwrap(), &confirmed));
}

#[test]
fn pin_replies_respect_card_pane_and_publication_order() {
    let mut state = State::default();
    let a = item("fix", "app");
    let b = item("fix", "docs");
    let card = CardRef::of(&a);
    let other = CardRef::of(&b);
    let listing = board(vec![a.clone(), b]);
    connected(&mut state, 1, listing.clone());
    let Some(Effect::Pin { ticket: old, .. }) =
        state.update(Action::Pin(card.clone(), Some(Column::Stale)))
    else {
        panic!("pin")
    };
    let Some(Effect::Pin {
        ticket: unrelated, ..
    }) = state.update(Action::Pin(other, Some(Column::InReview)))
    else {
        panic!("other pin")
    };
    state.update(Action::Pinned(
        unrelated,
        Err("other project refused".into()),
    ));
    assert_eq!(state.item(&card).unwrap().column, Column::Stale);

    state.reset();
    connected(&mut state, 1, listing.clone());
    assert!(!state.item(&card).unwrap().pinned);
    assert!(
        state
            .update(Action::Pin(card.clone(), Some(Column::InReview)))
            .is_none(),
        "the reopened pane waits for its earlier write to finish"
    );
    let Some(Effect::Pin {
        ticket: current,
        column: Some(Column::InReview),
        ..
    }) = state.update(Action::Pinned(old.clone(), Err("old pane".into())))
    else {
        panic!("latest pin")
    };
    assert!(
        state
            .update(Action::Pinned(old, Err("duplicate".into())))
            .is_none()
    );
    state.update(Action::Pinned(current, Ok(version(2))));
    watched(&mut state, 2, listing);
    assert_eq!(
        state.item(&card).unwrap().column,
        Column::InReview,
        "an older publication can arrive after the write reply"
    );
    // A newer board is authoritative, even when another window has pinned it since.
    let mut external = a;
    external.column = Column::Stale;
    external.pinned = true;
    watched(&mut state, 3, board(vec![external]));
    assert_eq!(state.item(&card).unwrap().column, Column::Stale);
}

#[test]
fn an_old_failure_cannot_settle_a_new_selection_of_the_same_column() {
    let mut state = State::default();
    let item = item("fix", "app");
    let card = CardRef::of(&item);
    connected(&mut state, 1, board(vec![item]));
    let Some(Effect::Pin { ticket, .. }) =
        state.update(Action::Pin(card.clone(), Some(Column::Stale)))
    else {
        panic!("pin")
    };
    state.update(Action::Pin(card.clone(), Some(Column::InReview)));
    state.update(Action::Pin(card.clone(), Some(Column::Stale)));
    assert!(matches!(
        state.update(Action::Pinned(ticket, Err("first write failed".into()))),
        Some(Effect::Pin {
            column: Some(Column::Stale),
            ..
        })
    ));
    assert_eq!(state.item(&card).unwrap().column, Column::Stale);
}

#[test]
fn stale_work_actions_cannot_retarget_a_destination_or_reopened_pane() {
    let mut state = State::default();
    let mut a = item("fix", "app");
    let b = item("fix", "docs");
    let old_path = PathBuf::from("/repos/old");
    a.worktree = Some(crate::work::Worktree {
        path: old_path.clone(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    let card = CardRef::of(&a);
    let other = CardRef::of(&b);
    let original = board(vec![a.clone(), b.clone()]);
    connected(&mut state, 1, original.clone());
    let pane = state.pane();
    let generation = state.watch_generation();
    a.worktree.as_mut().unwrap().path = "/repos/replacement".into();
    watched(&mut state, 2, board(vec![a, b.clone()]));
    assert!(
        state
            .update(Action::Open(
                card.clone(),
                Some(Destination::Worktree(old_path))
            ))
            .is_none()
    );
    state.update(Action::Menu(other.clone(), true));
    state.update(Action::Menu(card.clone(), false));
    state.update(Action::Dismiss(card.control_id("actions")));
    assert_eq!(state.menu.as_ref(), Some(&other));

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
    state.update(Action::Rendered(
        pane,
        Box::new(Action::Scope(Some(other.project.clone()))),
    ));
    state.update(Action::Scope(Some(card.project)));
    assert!(state.scope.is_none());
    assert_eq!(state.visible().count(), 1);
}

#[test]
fn a_card_menu_closes_when_its_card_leaves_the_board() {
    let mut state = State::default();
    watched(&mut state, 1, board(vec![item("feat/board", "cagents")]));
    let card = CardRef::of(&state.board.as_ref().unwrap().items[0]);
    state.update(Action::Menu(card.clone(), true));
    watched(&mut state, 2, board(vec![item("feat/board", "cagents")]));
    assert_eq!(state.menu.as_ref(), Some(&card));
    watched(&mut state, 3, board(vec![item("feat/other", "cagents")]));
    assert_eq!(state.menu, None);
    // A card that comes back does not reopen its menu.
    watched(&mut state, 4, board(vec![item("feat/board", "cagents")]));
    assert_eq!(state.menu, None);
}

#[test]
fn an_open_pull_request_says_its_checks_and_review_as_named_glyphs() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    let mut pull_request = PullRequest {
        number: 42,
        title: "Fix login redirect".into(),
        url: "https://github.com/o/redact/pull/42".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: true,
        checks: Some(crate::work::Checks {
            passed: 10,
            failed: 2,
            pending: 0,
            ..Default::default()
        }),
        review: Some(crate::work::Review::ChangesRequested),
        updated_at: String::new(),
        read: None,
        size: None,
        created_at: None,
        mergeable: None,
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let described = |pull_request: &PullRequest| {
        let mut element: Element<'_, ()> =
            widget::row::with_children(pull_request_badges(pull_request)).into();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(400.0, 40.0)),
        );
        let mut texts = Vec::new();
        element.as_widget_mut().operate(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &mut Texts(&mut texts),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let names = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter_map(|node| node.node().label().map(str::to_owned))
            .collect::<Vec<_>>();
        (names, texts, node.size().height)
    };
    let (names, texts, height) = described(&pull_request);
    assert_eq!(names, ["Checks: 2 failing, 10 passed", "Changes requested"]);
    assert!(texts.is_empty(), "no words are drawn: {texts:?}");
    assert_eq!(height, f32::from(design::COMPACT_ICON_SIZE));
    pull_request.checks = Some(crate::work::Checks {
        cancelled: 1,
        skipped: 2,
        ..Default::default()
    });
    assert_eq!(
        described(&pull_request).0,
        ["Checks: 1 cancelled, 2 skipped", "Changes requested"]
    );
    // A merged pull request's checks and review are history; its state
    // glyph says all a card needs.
    pull_request.state = PullRequestState::Merged;
    assert!(described(&pull_request).0.is_empty());

    struct Texts<'a>(&'a mut Vec<String>);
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
            _bounds: iced::Rectangle,
            text: &str,
        ) {
            self.0.push(text.to_owned());
        }
    }
}

/// What became of a pull request's problems is said on its card and row
/// and aloud while it is open, and an agent the person closed is replaced
/// only from there.
#[test]
fn a_card_says_what_became_of_its_pull_requests_problems() {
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
    let start = || Action::StartAgent(CardRef::of(&card), 42);

    told(&mut state, SendBack::Sent);
    for (texts, names) in [card_words(&state, &card), row_words(&state, &card)] {
        assert!(texts.iter().any(|text| text == "Sent back to its agent"));
        assert!(
            names
                .iter()
                .any(|name| name.ends_with(". Sent back to its agent"))
        );
        assert!(!texts.iter().any(|text| text == "Start an agent"));
    }
    let (texts, _) = card_words(&state, &other);
    assert!(!texts.iter().any(|text| text.contains("Sent back")));
    assert!(state.update(start()).is_none(), "its agent is at work");

    told(&mut state, SendBack::AgentClosed);
    for (texts, names) in [card_words(&state, &card), row_words(&state, &card)] {
        assert!(
            texts
                .iter()
                .any(|text| text == "Needs you: its agent is closed")
        );
        assert!(names.iter().any(|name| name == "Start an agent for #42"));
    }
    assert!(matches!(
        state.update(start()),
        Some(Effect::StartAgent { project, number: 42, worktree: Some(worktree) })
            if project == card.project && Some(&worktree) == card.worktree.as_ref().map(|at| &at.path)
    ));
    assert!(
        state
            .update(Action::StartAgent(CardRef::of(&card), 7))
            .is_none()
    );
    assert!(
        state
            .update(Action::StartAgent(CardRef::of(&other), 42))
            .is_none()
    );

    let mut merged = card.clone();
    merged.pull_request.as_mut().unwrap().state = PullRequestState::Merged;
    assert!(state.send_back(&merged).is_none());

    let stale = state.watch_generation();
    state.reconnect();
    state.update(Action::Watched(stale, Watch::SentBack(Vec::new())));
    assert!(
        state.send_back(&card).is_some(),
        "an old watch says nothing"
    );
    state.update(Action::Watched(
        state.watch_generation(),
        Watch::SentBack(Vec::new()),
    ));
    assert!(state.send_back(&card).is_none());
}

/// The words a list row draws and the names its controls and marks
/// publish, in tree order.
fn row_words(state: &State, item: &Item) -> (Vec<String>, Vec<String>) {
    words(state.row(item).map(|_| ()), 900.0)
}

/// The same of a board card, at a lane's width.
fn card_words(state: &State, item: &Item) -> (Vec<String>, Vec<String>) {
    words(state.card(item).map(|_| ()), COLUMN_WIDTH)
}

fn words(mut element: Element<'_, ()>, width: f32) -> (Vec<String>, Vec<String>) {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    struct Texts<'a>(&'a mut Vec<String>);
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
            _bounds: iced::Rectangle,
            text: &str,
        ) {
            self.0.push(text.to_owned());
        }
    }
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 400.0)),
    );
    let mut texts = Vec::new();
    element.as_widget_mut().operate(
        &mut tree,
        Layout::new(&node),
        &renderer,
        &mut Texts(&mut texts),
    );
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let names = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(str::to_owned))
        .collect();
    (texts, names)
}

/// A list row leads with its pull request and names its branch and
/// project beneath it in plain words. What needs the user is a glyph
/// that says itself; the folder, the counts against the base and a
/// column its glyph already implies are not drawn.
#[test]
fn a_list_row_leads_with_its_pull_request_and_marks_what_needs_the_user() {
    let mut state = State::default();
    let mut card = item("feat/android", "cagents");
    card.worktree = Some(crate::work::Worktree {
        path: "/repos/cagents/.worktrees/android".into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    card.comparison = Some(Comparison {
        base: "origin/main".into(),
        ahead: 6,
        behind: 22,
    });
    card.dirty = Some(Dirty {
        paths: 3,
        conflicted: 0,
        newest_modified_at_unix_ms: None,
    });
    card.pull_request = Some(PullRequest {
        number: 1089,
        title: "Add the Android app".into(),
        url: "https://github.com/o/cagents/pull/1089".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: false,
        checks: None,
        review: None,
        updated_at: String::new(),
        // Read a moment before the board was generated, so its state
        // is current.
        read: Some(crate::work::Read::new("reader", 1_000)),
        size: None,
        created_at: None,
        mergeable: None,
    });
    card.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(true),
        unpulled: None,
    });
    card.column = Column::InReview;
    card.derived = Column::InReview;
    let mut landed = item("fix/login", "cagents");
    landed.column = Column::Landed;
    landed.derived = Column::Landed;
    connected(&mut state, 1, board(vec![card.clone(), landed.clone()]));

    let (texts, names) = row_words(&state, &card);
    assert_eq!(
        texts,
        ["Add the Android app", "—", "#1089 · feat/android · cagents"],
        "{names:?}"
    );
    assert!(
        names.iter().any(|name| name == "3 uncommitted changes"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name == crate::ui_controls::UNPUSHED_LABEL),
        "{names:?}"
    );
    // As a conversation's Work list marks it: its author pushed again
    // from elsewhere, and nothing of the card's is missing from it.
    // and before its review.
    let mut moved = card.clone();
    moved.head_comparison = Some(crate::work::HeadComparison {
        unpushed: Some(false),
        unpulled: Some(true),
    });
    moved.pull_request.as_mut().unwrap().review = Some(crate::work::Review::ChangesRequested);
    connected(&mut state, 2, board(vec![moved.clone(), landed.clone()]));
    let (_, moved_names) = row_words(&state, &moved);
    let at = |label: &str| moved_names.iter().position(|name| name == label);
    let unpulled = at(crate::ui_controls::UNPULLED_LABEL);
    let review = at(crate::ui_controls::review_label(
        crate::work::Review::ChangesRequested,
    ));
    assert!(
        unpulled.is_some() && review.is_some() && unpulled < review,
        "{moved_names:?}"
    );
    assert!(
        !moved_names
            .iter()
            .any(|name| name == crate::ui_controls::UNPUSHED_LABEL),
        "{moved_names:?}"
    );
    // What the daemon does not know is not marked either way.
    let mut unknown = card.clone();
    unknown.head_comparison = None;
    connected(&mut state, 3, board(vec![unknown.clone(), landed.clone()]));
    let (_, unknown_names) = row_words(&state, &unknown);
    assert!(
        !unknown_names
            .iter()
            .any(|name| name == crate::ui_controls::UNPUSHED_LABEL
                || name == crate::ui_controls::UNPULLED_LABEL),
        "{unknown_names:?}"
    );
    connected(&mut state, 4, board(vec![card.clone(), landed.clone()]));
    // Its state and column, which no word on it draws, are in its name.
    assert!(
        names.iter().any(|name| name
            == "Open Add the Android app, #1089, feat/android, open pull request, In review"),
        "{names:?}"
    );
    // A branch without a pull request is named by the branch, and a
    // column nothing else implies is said.
    let (texts, _) = row_words(&state, &landed);
    assert_eq!(texts, ["fix/login", "Landed", "—", "cagents"]);
    // In one project's scope, the project goes unsaid.
    state.update(Action::Scope(Some(landed.project.clone())));
    let (texts, _) = row_words(&state, &landed);
    assert_eq!(texts, ["fix/login", "Landed", "—"]);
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

/// An agent whose build still runs is not idle on its card: the card is
/// marked, and says which command it is. None of it hides the pull request.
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

    let mut card = item("feature", "atlas");
    for sessions in [vec![build.clone()], vec![server.clone()]] {
        card.sessions = sessions;
        assert_eq!(agents_state(&card), Some(AttentionState::Background));
        assert!(
            open_name(&card, Holds::at(0, None))
                .contains(", an agent is running something in the background, ")
        );
    }
    card.pull_request = Some(PullRequest {
        number: 212,
        title: "Rank search results by recency".into(),
        url: "https://github.com/o/atlas/pull/212".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".into(),
        contains_local_head: true,
        checks: None,
        review: None,
        updated_at: "2026-10-21T00:00:00Z".into(),
        read: None,
        size: None,
        created_at: None,
        mergeable: None,
    });
    card.sessions = vec![build];
    assert_eq!(agents_state(&card), Some(AttentionState::Background));
    card.sessions.push(session(
        2,
        Some(crate::agent::Provider::Codex),
        ActivityState::Approval,
    ));
    assert_eq!(agents_state(&card), Some(AttentionState::Approval));
    assert!(matches!(Leading::of(&card), Leading::PullRequest(_)));
}

/// An agent that stopped is not idle on its card, and a shell is not an idle
/// agent. The mark of the card's agents shows it before one at work.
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
    card.sessions = vec![limited.clone(), failed.clone()];
    assert_eq!(agents_state(&card), Some(AttentionState::Failed));
    card.sessions.insert(0, working);
    assert_eq!(agents_state(&card), Some(AttentionState::Failed));
    assert_eq!(
        urgent_sessions(&card)
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        [terminal(1), terminal(2), terminal(3)]
    );
    connected(&mut state, 1, board(vec![card.clone()]));
    let (_, names) = card_words(&state, &card);
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Focus Claude") && name.contains(", Crashed; ")),
        "{names:?}"
    );
}

/// A checkout whose HEAD is detached is called by its folder, which says
/// what it is for; that it is detached is said where its state is, on
/// its glyph and in its name, and its search finds it by either.
#[test]
fn a_detached_checkout_is_called_by_its_folder() {
    let mut state = State::default();
    let path = PathBuf::from("/repos/atlas/.worktrees/pr-207-review");
    let mut card = item("unused", "atlas");
    card.key = ItemKey::Worktree(path.clone());
    card.branch = None;
    card.head = Some(crate::work::Head {
        oid: "4af0965aa1".into(),
        committed_at_unix_ms: None,
    });
    card.worktree = Some(crate::work::Worktree {
        path,
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    connected(&mut state, 1, board(vec![card.clone()]));

    let (texts, names) = card_words(&state, &card);
    assert_eq!(texts[0], "pr-207-review", "{texts:?}");
    assert!(
        !texts.iter().any(|text| text.contains("Detached")),
        "{texts:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name == "Open pr-207-review, Detached worktree, Started"),
        "{names:?}"
    );
    let (texts, _) = row_words(&state, &card);
    assert_eq!(texts[0], "pr-207-review", "{texts:?}");
    assert!(
        details(&card)
            .unwrap()
            .starts_with("Detached HEAD at 4af0965\n")
    );
    state.update(Action::Filter(SearchEvent::Input("detached".into())));
    assert_eq!(state.visible().count(), 1);
    state.update(Action::Filter(SearchEvent::Input("207".into())));
    assert_eq!(state.visible().count(), 1);
    // Its name says that an agent is at work too.
    card.sessions = vec![session(
        1,
        Some(crate::agent::Provider::Claude),
        ActivityState::Working,
    )];
    assert_eq!(
        open_name(&card, Holds::default()),
        "Open pr-207-review, Detached worktree, an agent is working, Started"
    );
    card.sessions.clear();
    // The primary checkout's folder is the project's name, which would
    // read as the project rather than a detached checkout.
    card.worktree.as_mut().unwrap().primary = true;
    assert_eq!(title(&card), "Detached HEAD");
}

/// Without a pull request, a card leads with what its first commit or its
/// agent says the work is, and names its branch or folder beneath it.
#[test]
fn a_card_leads_with_the_words_its_commits_or_its_agent_have_for_it() {
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    connected(&mut state, 1, board(vec![card.clone()]));
    let (texts, _) = card_words(&state, &card);
    assert_eq!(texts[..2], ["feat/search", "atlas"], "{texts:?}");

    card.sessions = vec![crate::work::Session {
        title: Some("Search ranking".into()),
        ..session(1, Some(crate::agent::Provider::Claude), ActivityState::Idle)
    }];
    let (texts, _) = card_words(&state, &card);
    assert_eq!(texts[..2], ["Search ranking", "feat/search · atlas"]);

    card.subject = Some("Rank search results by recency".into());
    connected(&mut state, 2, board(vec![card.clone()]));
    for (texts, names) in [card_words(&state, &card), row_words(&state, &card)] {
        assert_eq!(texts[0], "Rank search results by recency", "{texts:?}");
        assert!(
            texts.contains(&"feat/search · atlas".to_owned()),
            "{texts:?}"
        );
        assert!(
            names
                .iter()
                .any(|name| name
                    == "Open Rank search results by recency, feat/search, Branch, Started"),
            "{names:?}"
        );
    }
    for query in ["recency", "feat/search"] {
        state.update(Action::Filter(SearchEvent::Input(query.into())));
        assert_eq!(state.visible().count(), 1, "{query}");
    }

    // A checkout on no branch still says so.
    card.key = ItemKey::Worktree("/repos/atlas/.worktrees/try".into());
    card.branch = None;
    card.worktree = Some(crate::work::Worktree {
        path: "/repos/atlas/.worktrees/try".into(),
        primary: false,
        locked: false,
        created_at_unix_ms: None,
    });
    card.sessions[0].state = ActivityState::Working;
    let (texts, _) = card_words(&state, &card);
    assert_eq!(
        texts[..2],
        ["Rank search results by recency", "try · atlas"]
    );
    assert_eq!(
        open_name(&card, Holds::default()),
        "Open Rank search results by recency, try, Detached worktree, an agent is working, Started"
    );
}

/// A card leads with its pull request's title, as its list row does, and
/// names its number, branch and project quietly beneath it, with its age.
#[test]
fn a_card_leads_with_its_pull_request_like_its_list_row() {
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.pull_request = Some(PullRequest {
        number: 212,
        title: "Rank search results by recency".into(),
        url: "https://github.com/o/atlas/pull/212".into(),
        state: PullRequestState::Open,
        draft: true,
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
    connected(&mut state, 1, board(vec![card.clone()]));
    let (texts, _) = card_words(&state, &card);
    assert_eq!(
        texts,
        [
            "Rank search results by recency",
            "#212 · feat/search · atlas",
            "—"
        ]
    );
    let (row, _) = row_words(&state, &card);
    assert_eq!(row[0], texts[0]);
}

/// A card shows its pull request's state, checks and review only while
/// its project's last successful poll vouches for them, by the rule the
/// sidebar and the chat's links follow, and says when GitHub last
/// confirmed it once that has lapsed.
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

    assert_eq!(state.hold_pull_requests(2_000), Some(lapse));
    let holds = state.holds(&card);
    assert!(holds.shows(WorktreePullRequestState::Open));
    assert!(open_name(&card, holds).contains("open pull request"));
    let (_, marks) = card_words(&state, &card);
    assert!(
        marks.iter().any(|said| said.contains("Checks")),
        "{marks:?}"
    );

    assert_eq!(state.hold_pull_requests(lapse), None);
    let holds = state.holds(&card);
    assert!(!holds.shows(WorktreePullRequestState::Open));
    let name = open_name(&card, holds);
    assert!(name.contains("open as of "), "{name}");
    let (_, marks) = card_words(&state, &card);
    assert!(
        !marks.iter().any(|said| said.contains("Checks")),
        "{marks:?}"
    );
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
    let (_, marks) = card_words(&state, &card);
    assert!(
        !marks
            .iter()
            .any(|said| said.contains("Checks") || said.contains("Approved")),
        "checks and review must stay tied to the board's own evidence: {marks:?}"
    );
    assert_eq!(state.hold_pull_requests(later_lapse), None);
    assert!(!state.holds(&card).shows(WorktreePullRequestState::Open));
}

/// Several agents are one mark with their count, as a channel's are in
/// the sidebar. Pressing it focuses the one most in need of the user,
/// whose state it shows, and the menu focuses any of them.
#[test]
fn a_cards_agents_are_one_counted_mark_that_focuses_the_most_urgent() {
    use crate::agent::Provider;
    let mut state = State::default();
    let mut card = item("feat/search", "atlas");
    card.column = Column::Active;
    card.sessions = vec![
        session(1, Some(Provider::Claude), ActivityState::Working),
        session(2, Some(Provider::Claude), ActivityState::Idle),
        session(3, Some(Provider::Claude), ActivityState::Question),
        session(4, Some(Provider::Claude), ActivityState::Approval),
    ];
    card.sessions[3].title = Some("Run the tests".into());
    connected(&mut state, 1, board(vec![card.clone()]));

    assert_eq!(
        urgent_sessions(&card)
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
        [terminal(4), terminal(3), terminal(1), terminal(2)]
    );
    assert_eq!(agents_state(&card), Some(AttentionState::Approval));
    let (texts, names) = card_words(&state, &card);
    // One mark and its count, not a glyph per agent.
    assert_eq!(
        texts.iter().filter(|text| *text == "4").count(),
        1,
        "{texts:?}"
    );
    let focus = names
        .iter()
        .filter(|name| name.starts_with("Focus "))
        .collect::<Vec<_>>();
    assert_eq!(focus.len(), 1, "{names:?}");
    assert!(
        focus[0].starts_with("Focus Run the tests, Waiting for your permission; Claude"),
        "{focus:?}"
    );
    // A list row carries the same mark.
    let (texts, names) = row_words(&state, &card);
    assert_eq!(
        texts.iter().filter(|text| *text == "4").count(),
        1,
        "{texts:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(
                |name| name.starts_with("Focus Run the tests, Waiting for your permission; Claude")
            )
            .count(),
        1,
        "{names:?}"
    );
    // A second provider working does not take the mark from the agent
    // pressing it focuses.
    card.sessions[0].provider = Some(Provider::Codex);
    connected(&mut state, 2, board(vec![card.clone()]));
    let (_, names) = card_words(&state, &card);
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("Focus Run the tests, Waiting for your permission; ")),
        "{names:?}"
    );
    // Titled sessions name their providers in the tooltip; untitled ones
    // already lead with them.
    let tip = state.sessions_tip(&card);
    assert!(
        tip.contains("Run the tests · Claude Code: Waiting for your permission"),
        "{tip}"
    );
    assert!(tip.contains("\nCodex: Working"), "{tip}");
    assert!(!tip.contains("Codex · Codex"), "{tip}");
}

#[test]
fn failed_and_limited_agents_keep_a_visible_mark_beside_the_cards_agents() {
    use crate::agent::Provider;
    use crate::agent::standing::{Failure, Standing};
    use cosmic::iced::advanced::{layout, widget::Tree};

    let mut state = State::default();
    let mut card = item("feat/limits", "atlas");
    card.column = Column::Active;
    let mut limited = session(1, Some(Provider::Claude), ActivityState::Idle);
    limited.title = Some("Migrate store".into());
    limited.standing = Some(Standing::Limited);
    card.sessions = vec![limited];
    connected(&mut state, 1, board(vec![card.clone()]));

    let mut idle_card = card.clone();
    idle_card.sessions[0].standing = Some(Standing::Idle);

    let mark_width = |item: &Item| {
        let mut element = state.agents(item).unwrap();
        let mut tree = Tree::new(element.as_widget());
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(200.0, 40.0));
        element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits)
            .size()
            .width
    };
    let idle_width = mark_width(&idle_card);
    let limited_width = mark_width(&card);
    assert!(
        limited_width > idle_width,
        "a usage-limited agent should draw an attention mark beside its provider mark ({limited_width} <= {idle_width})"
    );
    card.sessions[0].standing = Some(Standing::Failed(Failure::Failed));
    let failed_width = mark_width(&card);
    assert!(
        failed_width > idle_width,
        "a failed agent should draw an attention mark beside its provider mark ({failed_width} <= {idle_width})"
    );
    assert_eq!(
        state.sessions_tip(&card),
        "Migrate store · Claude Code: Failed"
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
    card.column = Column::Active;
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
    // The mark focuses the one asking, by that name.
    let (_, names) = card_words(&state, &card);
    assert!(
        names.iter().any(|name| name
            .starts_with("Focus Claude Code 1 in Release notes, Waiting for your answer")),
        "{names:?}"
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

/// Frames of a Work board at a long-lived installation's scale, 600 cards
/// and, for headroom, 3,000, every one with an open pull request whose
/// checks and review are known, and most with one to five agents and
/// terminals in every state, in the board and list layouts. A rebuilt
/// frame makes the view again, as every message does; a scrolled frame
/// delivers a wheel step and the redraw that follows it, as scrolling
/// does. Run it optimized:
///
/// ```sh
/// scripts/cargo-gate test --locked --profile local -p cagents-ui \
///     --lib -- --ignored --nocapture work_ui::tests::board_frame_workload
/// ```
#[test]
#[ignore = "timing workload; run optimized with --ignored --nocapture"]
fn board_frame_workload() {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use std::time::{Duration, Instant};
    const FRAMES: usize = 48;
    const WARMUP: usize = 8;
    const SCREEN: iced::Size = iced::Size::new(1240.0, 900.0);
    const STEP: f32 = 96.0;

    /// The furthest any scrollable has been scrolled down.
    struct Scrolled(f32);
    impl iced::advanced::widget::Operation for Scrolled {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn scrollable(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: iced::Rectangle,
            _content_bounds: iced::Rectangle,
            translation: iced::Vector,
            _state: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            self.0 = self.0.max(translation.y);
        }
    }

    let reviews = [
        Some(crate::work::Review::Approved),
        Some(crate::work::Review::ChangesRequested),
        Some(crate::work::Review::Required),
        None,
    ];
    let activity = [
        ActivityState::Working,
        ActivityState::Approval,
        ActivityState::Question,
        ActivityState::Idle,
        ActivityState::Plan,
    ];
    let millis = |took: Duration| took.as_secs_f64() * 1e3;
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let theme = cosmic::Theme::dark();
    let style = iced::advanced::renderer::Style::default();
    for cards in [600, 3000] {
        let items = (0..cards)
            .map(|index| {
                let mut item = item(&format!("feature/change-{index}"), "cagents");
                item.column = [Column::Active, Column::InProgress, Column::InReview][index % 3];
                item.pull_request = Some(PullRequest {
                    number: index as u64 + 1,
                    title: format!("Change number {index}"),
                    url: format!("https://github.com/o/cagents/pull/{}", index + 1),
                    state: PullRequestState::Open,
                    draft: false,
                    head_oid: "a".into(),
                    contains_local_head: true,
                    checks: Some(crate::work::Checks {
                        passed: 40 + index as u32 % 7,
                        failed: index as u32 % 3,
                        pending: index as u32 % 2,
                        ..Default::default()
                    }),
                    review: reviews[index % reviews.len()],
                    updated_at: String::new(),
                    read: None,
                    size: None,
                    created_at: None,
                    mergeable: None,
                });
                // Sorted, labelled and laid out as one layered mark
                // per card or row.
                item.sessions = (0..index % 6)
                    .map(|n| {
                        let mut session = session(
                            (index * 8 + n) as u128,
                            [
                                Some(crate::agent::Provider::Claude),
                                Some(crate::agent::Provider::Codex),
                                None,
                            ][n % 3],
                            activity[(index + n) % activity.len()],
                        );
                        session.title = (n % 2 == 0).then(|| format!("Review change {index}.{n}"));
                        session
                    })
                    .collect();
                item
            })
            .collect();
        let mut state = State::default();
        connected(&mut state, 1, board(items));
        // Within the first lane, and within the list.
        for (name, list, pointer) in [
            ("board", false, iced::Point::new(120.0, 500.0)),
            ("list", true, iced::Point::new(620.0, 500.0)),
        ] {
            if list {
                state.update(Action::Layout(Layout::List));
            }
            let mut cache = Cache::new();
            // The view is built lazily inside layout, so building the
            // interface is where the cards' widgets are made.
            let mut stages = [Duration::ZERO; 2];
            for frame in 0..WARMUP + FRAMES {
                let clock = Instant::now();
                let health = crate::daemon_health::State::default();
                let mut ui = UserInterface::build(
                    state.view(false, &shortcuts, &health),
                    SCREEN,
                    std::mem::replace(&mut cache, Cache::new()),
                    &mut renderer,
                );
                let built = clock.elapsed();
                let clock = Instant::now();
                ui.draw(
                    &mut renderer,
                    &theme,
                    &style,
                    iced::mouse::Cursor::Unavailable,
                );
                let drawn = clock.elapsed();
                cache = ui.into_cache();
                if frame >= WARMUP {
                    for (stage, took) in stages.iter_mut().zip([built, drawn]) {
                        *stage += took;
                    }
                }
            }
            let [build, draw] = stages.map(|stage| millis(stage) / FRAMES as f64);

            let health = crate::daemon_health::State::default();
            let view = state.view(false, &shortcuts, &health);
            let mut ui = UserInterface::build(view, SCREEN, cache, &mut renderer);
            let cursor = iced::mouse::Cursor::Available(pointer);
            ui.draw(&mut renderer, &theme, &style, cursor);
            let wheel = iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -STEP },
            });
            let (mut total, mut worst) = (Duration::ZERO, Duration::ZERO);
            for frame in 0..WARMUP + FRAMES {
                let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(
                    iced::time::Instant::now(),
                ));
                let clock = Instant::now();
                let mut messages = Vec::new();
                let _ = ui.update(
                    &[wheel.clone(), redraw],
                    cursor,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut messages,
                );
                ui.draw(&mut renderer, &theme, &style, cursor);
                let took = clock.elapsed();
                if frame >= WARMUP {
                    total += took;
                    worst = worst.max(took);
                }
            }
            let mut scrolled = Scrolled(0.0);
            ui.operate(&renderer, &mut scrolled);
            assert!(
                scrolled.0 >= STEP * (WARMUP + FRAMES) as f32 * 0.9,
                "the {name} scrolled only {} px",
                scrolled.0
            );
            // The first wheel of a gesture, which on a board that scrolls
            // sideways decides where the gesture goes: a pointer motion
            // this long after the last wheel ends the gesture before.
            const GESTURES: usize = 8;
            let mut started = Duration::ZERO;
            for _ in 0..GESTURES {
                std::thread::sleep(Duration::from_millis(120));
                let moved =
                    iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer });
                let _ = ui.update(
                    &[moved],
                    cursor,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Vec::new(),
                );
                let clock = Instant::now();
                let _ = ui.update(
                    std::slice::from_ref(&wheel),
                    cursor,
                    &mut renderer,
                    &mut iced::advanced::clipboard::Null,
                    &mut Vec::new(),
                );
                started += clock.elapsed();
            }
            eprintln!(
                "work {name}, {cards} cards: rebuilt frame {build:.3} ms view, build and \
                     layout + {draw:.3} ms draw; scrolled frame {:.3} ms mean, {:.3} ms worst; \
                     a gesture's first wheel {:.3} ms",
                millis(total) / FRAMES as f64,
                millis(worst),
                millis(started) / GESTURES as f64,
            );
        }
    }
}

#[test]
fn the_wheel_scrolls_the_lane_under_the_pointer_when_the_board_scrolls_sideways() {
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    struct Offsets(Vec<iced::Vector>);
    impl iced::advanced::widget::Operation for Offsets {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation<()>),
        ) {
            operate(self);
        }
        fn scrollable(
            &mut self,
            _id: Option<&iced::advanced::widget::Id>,
            _bounds: iced::Rectangle,
            _content_bounds: iced::Rectangle,
            translation: iced::Vector,
            _state: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            self.0.push(translation);
        }
    }
    let items = (0..30)
        .map(|index| item(&format!("feature/change-{index}"), "cagents"))
        .collect();
    let mut state = State::default();
    connected(&mut state, 1, board(items));
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    // Too narrow for every lane, so the board scrolls sideways.
    let health = crate::daemon_health::State::default();
    let mut ui = UserInterface::build(
        state.view(false, &shortcuts, &health),
        iced::Size::new(1000.0, 700.0),
        Cache::new(),
        &mut renderer,
    );
    // The runtime redraws before any input arrives; a scrollable's first
    // redraw records its viewport.
    let _ = ui.update(
        &[iced::Event::Window(iced::window::Event::RedrawRequested(
            iced::time::Instant::now(),
        ))],
        iced::mouse::Cursor::Unavailable,
        &mut renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Vec::new(),
    );
    // Within the second lane, In progress, where the cards are.
    let position = iced::Point::new(440.0, 400.0);
    let now = iced::time::Instant::now();
    let _ = ui.update(
        &[
            iced::Event::Mouse(iced::mouse::Event::CursorMoved { position }),
            iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Lines { x: 0.0, y: -2.0 },
            }),
            iced::Event::Window(iced::window::Event::RedrawRequested(now)),
            iced::Event::Window(iced::window::Event::RedrawRequested(
                now + std::time::Duration::from_millis(200),
            )),
        ],
        iced::mouse::Cursor::Available(position),
        &mut renderer,
        &mut iced::advanced::clipboard::Null,
        &mut Vec::new(),
    );
    let mut offsets = Offsets(Vec::new());
    ui.operate(&renderer, &mut offsets);
    // The board's own scrollable stays put, and the lane scrolls.
    assert_eq!(
        offsets.0,
        [iced::Vector::new(0.0, 0.0), iced::Vector::new(0.0, 120.0)]
    );
}

#[test]
fn an_age_reads_inside_a_sentence() {
    let minute = 60_000;
    assert_eq!(ago(10 * minute, 10 * minute - 1_000), "just now");
    assert_eq!(ago(10 * minute, 5 * minute), "5 min ago");
    assert_eq!(ago(3 * 60 * minute, 0), "—");
}

/// Escape returns the keyboard to what opened a popover: the scope or
/// problems control, a card's actions control, or the card a right
/// click opened its menu on.
#[test]
fn dismissing_a_popover_returns_to_what_opened_it() {
    let item = item("fix", "cagents");
    let card = CardRef::of(&item);
    let mut state = State::default();
    connected(&mut state, 1, board(vec![item]));
    let dismissed = |state: &mut State, opener: widget::Id| {
        assert!(matches!(
            state.update(Action::Dismiss(opener.clone())),
            Some(Effect::ReturnFocus(to)) if to == opener
        ));
        assert!(!state.scope_menu && !state.problems_open && state.menu.is_none());
        assert!(
            state.update(Action::Dismiss(opener)).is_none(),
            "nothing open, nothing to return from"
        );
    };
    state.scope_menu = true;
    dismissed(&mut state, widget::Id::new(SCOPE_CONTROL_ID));
    state.problems_open = true;
    dismissed(&mut state, widget::Id::new(PROBLEMS_CONTROL_ID));
    for (open, role) in [
        (Action::Menu(card.clone(), true), "actions"),
        (Action::CardMenu(card.clone()), "open"),
    ] {
        state.update(open);
        let opener = state.menu_opener(&card);
        assert_eq!(opener, card.control_id(role));
        dismissed(&mut state, opener);
    }
}

#[test]
fn failed_and_stale_work_board_defer_to_daemon_health_outage_and_offer_retry_otherwise() {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let healthy = crate::daemon_health::State::Responsive;
    let outage = crate::daemon_health::State::Unreachable {
        since: std::time::SystemTime::UNIX_EPOCH,
    };
    let transport_error = "Couldn't view Work.\nI/O error while transferring IPC frame: Connection reset by peer (os error 104)";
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

    let stale_outage: Vec<String> = laid_out(loaded.header(false, &shortcuts, &outage), 700.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    assert!(
        stale_outage
            .iter()
            .any(|text| text.contains("Showing the Work board last read")),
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
