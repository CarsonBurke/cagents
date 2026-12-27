use super::*;
use crate::repository::RepositoryId;

fn worktree(path: &str, branch: &str, created: i64) -> SidebarWorktree {
    let mut row =
        SidebarWorktree::from_durable(WorktreeId::new(), path.into(), Some(branch.to_owned()));
    row.created_at_unix_ms = Some(created);
    row
}

fn project(name: &str, worktrees: Vec<SidebarWorktree>) -> SidebarProject {
    SidebarProject::new(
        ProjectId::new(),
        RepositoryId::new(),
        name.into(),
        format!("/src/{name}").into(),
        worktrees,
        vec![],
    )
}

/// The heading counts the rows listed beneath it, the main checkout
/// among them.
#[test]
fn the_heading_counts_every_listed_checkout() {
    let project = project(
        "widgets",
        vec![
            worktree("/src/widgets", "main", 0),
            worktree("/src/topic", "topic", 1),
        ],
    );
    assert!(project.is_primary_worktree(&project.worktrees[0].path));
    assert_eq!(worktree_count(&project), "2 worktrees");
}

/// A checkout's pull request says its state, checks and review only
/// while its project's last read of GitHub vouches for them, and then
/// says what it was and that GitHub has not confirmed it since.
#[test]
fn a_checkout_stops_announcing_its_pull_request_state_once_it_lapses() {
    use crate::ui_controls::Holds;
    let mut project = project("widgets", vec![worktree("/src/widgets", "fix", 0)]);
    let mut pull_request = crate::sidebar::SidebarPullRequest::new(
        project.id,
        20,
        "Change 20".into(),
        "https://github.com/acme/widgets/pull/20".parse().unwrap(),
        "fix".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Pending,
    );
    pull_request.state = Some(WorktreePullRequestState::Open);
    pull_request.needs_review = true;
    project.worktrees[0].set_pull_request(pull_request);
    let announced = |project: &SidebarProject| {
        let tree = &project.worktrees[0];
        let indicators = crate::sidebar::worktree_indicators(tree);
        row_name(tree, false, false, &indicators, 0, false)
    };
    let read = Some(1_000);
    let lapse = WorktreePullRequestState::Open.holds_until(read);

    // A read that still vouches for every state is the rows' default.
    let fresh = Holds::at(lapse - 1, read);
    assert!(project.pull_requests_held_as(fresh));
    project.hold_pull_requests(fresh);
    assert!(project.pull_requests_held_as(fresh));
    let name = announced(&project);
    assert!(name.contains("pull request #20 open"), "{name}");
    assert!(name.contains("review requested"), "{name}");
    let pr = project.worktrees[0].pull_request().unwrap();
    assert!(pr.active_checks().is_some());

    project.hold_pull_requests(Holds::at(lapse, read));
    let name = announced(&project);
    assert!(name.contains("pull request #20, open as of "), "{name}");
    assert!(!name.contains("review requested"), "{name}");
    let pr = project.worktrees[0].pull_request().unwrap();
    assert_eq!(pr.shown_state(), None);
    assert_eq!(pr.active_checks(), None);
    assert!(matches!(pr.state_words(), std::borrow::Cow::Borrowed(_)));
    assert!(matches!(
        pr.state_words_in_sentence(),
        std::borrow::Cow::Borrowed(_)
    ));

    // A newer read brings it all back.
    project.hold_pull_requests(Holds::at(lapse, Some(lapse)));
    assert!(announced(&project).contains("pull request #20 open"));
}

fn worktree_labels(state: &State, projects: &[SidebarProject]) -> Vec<String> {
    state
        .entries
        .iter()
        .map(|entry| match *entry {
            Entry::Project { project, .. } => format!("# {}", projects[project].name),
            Entry::Worktree {
                project, worktree, ..
            } => projects[project].worktrees[worktree].label().to_owned(),
            Entry::Operation { .. } => "operation".to_owned(),
            Entry::Folder { .. } => "folder".to_owned(),
            Entry::Note { .. } => "note".to_owned(),
        })
        .collect()
}

/// The filter's button and field, the layout switch's first control
/// and the open-project control, laid out in a header `width` wide.
fn header_controls(
    state: &State,
    projects: &[SidebarProject],
    width: f32,
) -> HashMap<String, iced::Rectangle> {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = View {
        state,
        projects,
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };
    crate::ui_controls::accessibility_probe::focusable_bounds(
        view.header(),
        width,
        &[FILTER_ID, FILTER_TOGGLE_ID],
    )
}

/// #7925: in a pane beside a chat, the header's controls wrap beneath
/// its title and a project's heading gives way before its actions, so
/// every control is laid out whole inside the pane, as wide as it is in
/// a wide one, and reports those bounds to assistive technology.
#[test]
fn every_header_and_heading_control_stays_whole_inside_a_narrow_pane() {
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let projects = [project(
        "acme-api-with-a-long-project-name",
        vec![
            worktree("/src/acme-api", "main", 0),
            worktree("/src/acme-api-fix", "fix", 1),
        ],
    )];
    let mut state = State::default();
    state.refresh(1, &projects);
    let view = View {
        state: &state,
        projects: &projects,
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };
    let widths = [900.0, 360.0, 285.0, 240.0];
    let header = crate::ui_controls::accessibility_probe::assert_controls_whole(
        || view.header(),
        1200.0,
        &widths,
    );
    for expected in ["Board", "Worktrees", "Candidates"] {
        assert!(header.iter().any(|name| name == expected), "{header:?}");
    }
    assert!(
        header.iter().any(|name| name.starts_with("Open project…")),
        "{header:?}"
    );
    let heading = crate::ui_controls::accessibility_probe::assert_controls_whole(
        || view.project_heading(&projects[0], true),
        1200.0,
        &widths,
    );
    for expected in ["New worktree…", "acme-api-with-a-long-project-name actions"] {
        assert!(heading.iter().any(|name| name == expected), "{heading:?}");
    }
}

/// #5703: a Git project's key is its common Git directory. Its heading
/// names the folder a person opened once, and a bare repository, which has no
/// checkout, keeps its own path. The main checkout row omits that path so it
/// is never repeated underneath. The project menu's Copy path item names the
/// same [`SidebarProject::folder`].
#[test]
fn a_project_is_shown_by_its_folder_not_its_git_directory() {
    use cosmic::iced::advanced::{layout, mouse, widget::Tree};

    let shortcuts = crate::settings::KeyboardShortcuts::default();
    // Git lists a bare repository itself as its first worktree.
    // A search for the other worktree leaves the folder's row out.
    let fix = || worktree("/src/acme-api-fix", "fix", 0);
    let main = |folder| worktree(folder, "main", 0);
    for (key, folder, worktrees, query) in [
        ("/src/acme-api/.git", "/src/acme-api", vec![fix()], ""),
        (
            "/src/acme-api/.git",
            "/src/acme-api",
            vec![main("/src/acme-api"), fix()],
            "",
        ),
        (
            "/src/acme-api/.git",
            "/src/acme-api",
            vec![main("/src/acme-api"), fix()],
            "api-fix",
        ),
        ("/src/mirror.git", "/src/mirror.git", vec![], ""),
        (
            "/src/mirror.git",
            "/src/mirror.git",
            vec![main("/src/mirror.git"), fix()],
            "",
        ),
    ] {
        let mut entity = project("acme-api", worktrees);
        entity.repository = key.into();
        assert_eq!(entity.folder(), std::path::Path::new(folder));
        let projects = [entity];
        let state = State {
            entries: list(&projects, query, PullRequestFilter::Any),
            ..State::default()
        };
        let view = View {
            state: &state,
            projects: &projects,
            editors: &[],
            device: None,
            current: None,
            focused: true,
            modal_open: false,
            shortcuts: &shortcuts,
        };
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = view.project_heading(&projects[0], true);
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 2000.0)),
        );
        let nodes = element.as_widget().a11y_nodes(
            layout::Layout::new(&node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let text: Vec<String> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .flat_map(|node| {
                let node = node.node();
                [node.label(), node.description(), node.value()]
            })
            .flatten()
            .map(str::to_owned)
            .collect();
        assert!(
            text.iter().any(|text| text.contains(folder)),
            "{key}: {text:?}"
        );
        if key.ends_with("/.git") {
            assert!(
                !text.iter().any(|text| text.contains(".git")),
                "{key}: {text:?}"
            );
        }
    }
}

/// The checkouts' filter rests as a search button on the title's line,
/// not a line of its own, and opens in place there; text keeps it open.
#[test]
fn the_filter_opens_in_place_on_the_title_line_and_stays_open_with_text() {
    let projects = vec![project(
        "cagents",
        vec![
            worktree("/src/cagents", "main", 0),
            worktree("/src/cagents-fix", "fix-login", 1),
        ],
    )];
    let mut state = State::default();
    state.refresh(1, &projects);
    let controls = header_controls(&state, &projects, 900.0);
    let button = controls[FILTER_TOGGLE_ID];
    assert!(!controls.contains_key(FILTER_ID));
    let widths = [900.0, 540.0, 360.0];
    let buttons = widths.map(|width| header_controls(&state, &projects, width)[FILTER_TOGGLE_ID]);

    assert!(matches!(
        state.update(Action::Filter(SearchEvent::Open)),
        Some(Effect::Focus(id)) if id == widget::Id::new(FILTER_ID)
    ));
    // In a narrow pane the title's line holds fewer controls, so the
    // field is compared with the button on its own line.
    for (width, button) in widths.into_iter().zip(buttons) {
        let field = header_controls(&state, &projects, width)[FILTER_ID];
        assert!(
            field.width <= crate::ui_controls::search_toggle::WIDTH + 0.5,
            "{width}: {field:?}"
        );
        assert!(field.x + field.width <= width, "{width}: {field:?}");
        assert!(
            (field.y + field.height / 2.0 - (button.y + button.height / 2.0)).abs() <= 0.5,
            "{width}: the field takes the button's line: {field:?} {button:?}"
        );
    }
    let field = header_controls(&state, &projects, 900.0)[FILTER_ID];
    assert!(
        (field.x + field.width - (button.x + button.width)).abs() < 0.5,
        "{field:?} ends where {button:?} did"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("fix".into()))));
    drop(state.update(Action::Filter(SearchEvent::Left)));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# cagents", "fix-login"]
    );
    assert!(header_controls(&state, &projects, 900.0).contains_key(FILTER_ID));
    // Escape clears it, lists everything again and folds it.
    assert!(matches!(
        state.update(Action::Filter(SearchEvent::Close)),
        Some(Effect::Focus(id)) if id == widget::Id::new(FILTER_TOGGLE_ID)
    ));
    state.refresh(1, &projects);
    assert_eq!(worktree_labels(&state, &projects).len(), 3);
    assert!(header_controls(&state, &projects, 900.0).contains_key(FILTER_TOGGLE_ID));

    // Closing the pane forgets it.
    drop(state.update(Action::Filter(SearchEvent::Input("fix".into()))));
    state.reset();
    assert!(!state.filter_shown());
    assert!(state.filter.query().is_empty());
}

#[test]
fn the_pull_request_filter_keeps_the_main_checkout_and_the_matching_others() {
    let mut projects = vec![project(
        "tools",
        vec![
            worktree("/src/tools", "main", 0),
            worktree("/src/tools-a", "fix-a", 1),
            worktree("/src/tools-b", "feat-index", 2),
        ],
    )];
    // The project keeps its own rows; the pull request is read onto one.
    let project_id = projects[0].id;
    let mut pr = crate::sidebar::SidebarPullRequest::new(
        project_id,
        7,
        "Fix a".into(),
        "https://github.com/acme/tools/pull/7".parse().unwrap(),
        "fix-a".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Unknown,
    );
    pr.base_ref = "main".into();
    projects[0]
        .worktrees
        .iter_mut()
        .find(|row| row.path == std::path::Path::new("/src/tools-a"))
        .unwrap()
        .set_pull_request(pr);
    let mut state = State::default();
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# tools", "main", "feat-index", "fix-a"]
    );
    assert!(matches!(
        state.update(Action::PullRequests(PullRequestFilter::With)),
        Some(Effect::SavePullRequestFilter(PullRequestFilter::With))
    ));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# tools", "main", "fix-a"]
    );
    state.set_pull_request_filter(PullRequestFilter::Without);
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# tools", "main", "feat-index"]
    );
    // Choosing the filter it has saves nothing.
    assert!(
        state
            .update(Action::PullRequests(PullRequestFilter::Without))
            .is_none()
    );
}

/// What the pane's body draws as text, in order.
fn body_texts(state: &State, projects: &[SidebarProject]) -> Vec<String> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    struct Texts(Vec<String>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = View {
        state,
        projects,
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut element = view.body();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(800.0, 400.0)),
    );
    let mut texts = Texts(Vec::new());
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
    texts.0
}

/// With only the worktrees that have a pull request listed, a query naming
/// one without doesn't say that nothing mentions it.
#[test]
fn nothing_found_names_the_pull_request_filter_that_may_hide_it() {
    let projects = vec![project(
        "tools",
        vec![
            worktree("/src/tools", "main", 0),
            worktree("/src/tools-a", "fix-login", 1),
        ],
    )];
    let mut state = State::default();
    drop(state.update(Action::Filter(SearchEvent::Input("login".into()))));
    for (filter, detail) in [
        (PullRequestFilter::Any, None),
        (
            PullRequestFilter::With,
            Some("No project or worktree with a pull request mentions “login”."),
        ),
    ] {
        state.set_pull_request_filter(filter);
        state.refresh(1, &projects);
        let drawn = body_texts(&state, &projects);
        assert_eq!(
            drawn
                .iter()
                .find(|text| text.contains("mentions"))
                .map(String::as_str),
            detail,
            "{drawn:?}"
        );
    }
}

#[test]
fn the_main_checkout_leads_and_a_query_keeps_what_it_finds() {
    let mut cagents = project(
        "cagents",
        vec![
            worktree("/src/cagents-old", "old-fix", 1),
            worktree("/src/cagents", "main", 0),
            worktree("/src/cagents-new", "new-feature", 2),
        ],
    );
    cagents.operations.push(WorktreeOperationRow {
        id: crate::model::OperationId::new(),
        label: "being-made".into(),
        detail: "Creating the worktree".into(),
        phase: WorktreeOperationPhase::Working,
        cancellable: true,
        reopenable: false,
    });
    let projects = vec![
        cagents,
        project("notes", vec![worktree("/src/notes", "trunk", 0)]),
        project(
            "tools",
            vec![
                worktree("/src/tools", "main", 0),
                worktree("/src/tools-a", "fix-a", 1),
                worktree("/src/tools-b", "feat-index", 2),
            ],
        ),
    ];
    let mut state = State::default();
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        [
            "# cagents",
            "main",
            "operation",
            "new-feature",
            "old-fix",
            "# notes",
            "trunk",
            "# tools",
            "main",
            "feat-index",
            "fix-a",
        ],
        "each project's main checkout first, then what is being created, then its newest \
             worktrees"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("fix".into()))));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# cagents", "old-fix", "# tools", "fix-a", "feat-index"],
        "a row spelling the query out leads one that only contains its letters"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("bmade".into()))));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# cagents", "operation"],
        "a creation is found by the name its worktree will have, as a worktree is"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("ne".into()))));
    state.refresh(1, &projects);
    assert_eq!(
        &worktree_labels(&state, &projects)[..3],
        ["# cagents", "new-feature", "operation"],
        "a creation that only contains the query's letters follows a worktree spelling it out"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("new-feat".into()))));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# cagents", "new-feature"],
        "a branch query keeps its project heading and the rows it finds, and not the \
             creation it does not find"
    );

    drop(state.update(Action::Filter(SearchEvent::Input("notes".into()))));
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# notes", "trunk"],
        "a project's name keeps every checkout of it"
    );
}

fn pane(title: &str, state: AgentState, position: usize) -> Agent {
    Agent {
        card: CardId::new(),
        title: title.into(),
        provider: Some(Provider::Claude),
        state,
        channel: None,
        last_used: None,
        position,
    }
}

fn titles(sessions: &[Session]) -> Vec<&str> {
    sessions.iter().map(|s| s.title.as_str()).collect()
}

fn channel(ordinal: u32) -> AgentChannel {
    AgentChannel {
        id: ChannelId::new(),
        ordinal,
    }
}

fn in_channel(mut agent: Agent, channel: AgentChannel) -> Agent {
    agent.channel = Some(channel);
    agent
}

/// What needs the user leads, then what is running, then what they were
/// in most recently, then the newest channels, then panes of no channel
/// in tab order, whatever order the window holds the panes in.
#[test]
fn a_checkout_lists_what_needs_the_user_then_what_they_used_last() {
    let mut used = pane("used", AgentState::Agent(Standing::Idle), 0);
    used.last_used = Some(3);
    let mut just_used = pane("just used", AgentState::Agent(Standing::Idle), 1);
    just_used.last_used = Some(0);
    let agents = vec![
        in_channel(
            pane("old", AgentState::Agent(Standing::Idle), 2),
            channel(1),
        ),
        used,
        pane("shell", AgentState::Shell, 9),
        pane("working", AgentState::Agent(Standing::Working), 3),
        just_used,
        pane("tab", AgentState::Agent(Standing::Idle), 7),
        in_channel(
            pane("new", AgentState::Agent(Standing::Idle), 8),
            channel(5),
        ),
        pane("asks", AgentState::Agent(Standing::Approval), 4),
        pane("starting", AgentState::Agent(Standing::Starting), 5),
    ];
    let listed = sessions(&agents);
    assert_eq!(
        titles(&listed),
        [
            "asks",
            "working",
            "starting",
            "just used",
            "used",
            "new",
            "old",
            "tab",
            "shell"
        ]
    );
    let mut reversed = agents.clone();
    reversed.reverse();
    assert_eq!(
        sessions(&reversed),
        listed,
        "the order is the panes', not the window's"
    );
}

/// A setup that needs a look leads and one still running follows, each apart
/// from its channel's other panes under the same name; one that finished
/// folds with the quiet ones.
#[test]
fn a_setup_is_listed_apart_by_how_it_went() {
    let new = channel(0);
    let setup =
        |state, position| in_channel(pane("fix-login", AgentState::Setup(state), position), new);
    let listed = sessions(&[
        setup(Setup::Finished, 0),
        in_channel(pane("fix-login", AgentState::Shell, 1), new),
        setup(Setup::Running, 2),
        setup(Setup::Failed, 3),
    ]);
    let states: Vec<_> = listed.iter().map(|s| (s.state, s.panes)).collect();
    assert_eq!(
        states,
        [
            (AgentState::Setup(Setup::Failed), 1),
            (AgentState::Setup(Setup::Running), 1),
            (AgentState::Setup(Setup::Finished), 1),
            (AgentState::Shell, 1),
        ]
    );
    assert!(AgentState::Setup(Setup::NotStarted).active());
    assert!(!AgentState::Setup(Setup::Finished).active());
}

/// A channel's panes whose tabs read the same are one session, so a chat
/// that goes on with a channel under its name is not listed twice; the
/// session goes to the one that most needs the user. A pane titled apart
/// from the rest of its channel is listed under its own title, as its tab
/// reads.
#[test]
fn a_channels_panes_that_read_the_same_are_one_session() {
    let login = channel(0);
    let first = in_channel(
        pane("Fix the login race", AgentState::Agent(Standing::Idle), 0),
        login,
    );
    let second = in_channel(
        pane(
            "Fix the login race",
            AgentState::Agent(Standing::Working),
            1,
        ),
        login,
    );
    let apart = in_channel(
        pane(
            "Review the retry budget",
            AgentState::Agent(Standing::Idle),
            2,
        ),
        login,
    );
    let elsewhere = in_channel(
        pane("Fix the login race", AgentState::Agent(Standing::Idle), 3),
        channel(0),
    );
    let alone = pane("Fix the login race", AgentState::Agent(Standing::Idle), 4);
    let listed = sessions(&[
        first,
        second.clone(),
        apart.clone(),
        elsewhere,
        alone.clone(),
    ]);
    assert_eq!(
        titles(&listed),
        [
            "Fix the login race",
            "Review the retry budget",
            "Fix the login race",
            "Fix the login race"
        ]
    );
    assert_eq!((listed[0].lead, listed[0].panes), (second.card, 2));
    assert_eq!(listed[0].state, AgentState::Agent(Standing::Working));
    assert_eq!((listed[1].lead, listed[1].panes), (apart.card, 1));
    assert_eq!((listed[3].lead, listed[3].panes), (alone.card, 1));
    // Different providers sharing one channel title stay distinct sessions so
    // neither provider is hidden behind the other's count.
    let mut codex = in_channel(
        pane(
            "Fix the login race",
            AgentState::Agent(Standing::Working),
            5,
        ),
        login,
    );
    codex.provider = Some(Provider::Codex);
    let mixed = sessions(&[second.clone(), codex.clone()]);
    assert_eq!(mixed.len(), 2);
    assert_eq!(
        mixed
            .iter()
            .map(|session| (session.provider, session.panes))
            .collect::<Vec<_>>(),
        [(Some(Provider::Claude), 1), (Some(Provider::Codex), 1)]
    );
}

#[test]
fn active_session_chips_keep_their_provider_mark_and_name() {
    use cosmic::iced::advanced::{layout, widget::Tree};

    let projects = vec![project("atlas", vec![worktree("/src/atlas", "main", 0)])];
    let row = (projects[0].id, projects[0].worktrees[0].id);
    let mut working = pane("Fix auth", AgentState::Agent(Standing::Working), 0);
    working.provider = Some(Provider::Codex);
    let mut idle = pane("Fix auth", AgentState::Agent(Standing::Idle), 1);
    idle.provider = Some(Provider::Codex);
    let mut state = State::default();
    state.set_agents(Agents::from([(row, vec![working, idle])]));
    let view = View {
        state: &state,
        projects: &projects,
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &crate::settings::KeyboardShortcuts::default(),
    };
    let listed = &state.sessions[&row];
    assert_eq!(listed.len(), 2);
    fn max_row_children(node: &layout::Node) -> usize {
        let own = node.children().len();
        node.children()
            .iter()
            .map(max_row_children)
            .fold(own, usize::max)
    }
    let chip_children = |session: &Session| {
        let mut element = view.session(session);
        let mut tree = Tree::new(element.as_widget());
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let limits = layout::Limits::new(iced::Size::ZERO, iced::Size::new(300.0, 40.0));
        let node = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        max_row_children(&node)
    };
    assert_eq!(
        (chip_children(&listed[0]), chip_children(&listed[1])),
        (3, 2),
        "working session chip should keep provider icon beside status mark"
    );
    let spoken = names(view.worktree(&projects[0], &projects[0].worktrees[0]));
    assert!(
        spoken
            .iter()
            .any(|name| name == "Go to Fix auth, Codex, working"),
        "{spoken:?}"
    );
}

/// A pane renamed in a projection that moved only titles is listed under
/// its new name, apart from the panes that still read as it did.
#[test]
fn a_renamed_pane_is_listed_under_its_new_name() {
    let listed = channel(0);
    let first = in_channel(
        pane("Conversation", AgentState::Agent(Standing::Idle), 0),
        listed,
    );
    let second = in_channel(
        pane("Conversation", AgentState::Agent(Standing::Idle), 1),
        listed,
    );
    let row = (ProjectId::new(), WorktreeId::new());
    let mut state = State::default();
    state.set_agents(Agents::from([(row, vec![first, second.clone()])]));
    assert_eq!(titles(&state.sessions[&row]), ["Conversation"]);
    state.retitle(|card| (card == second.card).then(|| "Fix the flaky test".into()));
    assert_eq!(
        titles(&state.sessions[&row]),
        ["Conversation", "Fix the flaky test"]
    );
}

/// A checkout lists a few sessions, or every active one up to a bound,
/// and folds the rest behind a control naming how many; never just one.
#[test]
fn a_busy_checkout_folds_all_but_its_first_sessions() {
    let listed = |active: usize, idle: usize| {
        let agents: Vec<Agent> = (0..active)
            .map(|n| pane("a", AgentState::Agent(Standing::Working), n))
            .chain((0..idle).map(|n| pane("i", AgentState::Agent(Standing::Idle), n)))
            .collect();
        shown_sessions(&sessions(&agents))
    };
    assert_eq!(listed(0, 3), 3);
    assert_eq!(
        listed(0, SHOWN_SESSIONS + 1),
        SHOWN_SESSIONS + 1,
        "no '1 more'"
    );
    assert_eq!(listed(0, 80), SHOWN_SESSIONS);
    assert_eq!(listed(2, 80), SHOWN_SESSIONS);
    assert_eq!(listed(9, 80), 9, "every working session shows");
    assert_eq!(listed(40, 80), SHOWN_ACTIVE_SESSIONS);
}

#[test]
fn showing_all_of_a_checkouts_sessions_lists_every_one_and_folds_again() {
    let project = project("app", vec![worktree("/src/app", "main", 0)]);
    let row = (project.id, project.worktrees[0].id);
    let projects = vec![project];
    let mut state = State::default();
    state.refresh(1, &projects);
    state.set_agents(Agents::from([(
        row,
        (0..40)
            .map(|n| {
                pane(
                    &format!("session {n}"),
                    AgentState::Agent(Standing::Idle),
                    n,
                )
            })
            .collect(),
    )]));
    let shown = |state: &State| {
        let view = View {
            state,
            projects: &projects,
            editors: &[],
            device: None,
            current: None,
            focused: true,
            modal_open: false,
            shortcuts: &crate::settings::KeyboardShortcuts::default(),
        };
        names(view.worktree(&projects[0], &projects[0].worktrees[0]))
    };
    let folded = shown(&state);
    let sessions = |names: &[String]| names.iter().filter(|n| n.starts_with("Go to ")).count();
    assert_eq!(sessions(&folded), SHOWN_SESSIONS);
    assert!(
        folded
            .iter()
            .any(|name| name == "Show all 40 sessions in main"),
        "{folded:?}"
    );
    // In tab order, as none is in a channel or was used.
    assert!(
        folded
            .iter()
            .any(|n| n == "Go to session 0, Claude Code, idle"),
        "{folded:?}"
    );

    // The control that replaces the pressed one keeps the keyboard.
    assert!(matches!(
        state.update(Action::ShowAllSessions { row, all: true }),
        Some(Effect::Focus(id)) if id == disclosure_id(row)
    ));
    let all = shown(&state);
    assert_eq!(sessions(&all), 40);
    assert!(
        all.iter()
            .any(|name| name == "Show fewer chats and terminals in main")
    );

    state.update(Action::ShowAllSessions { row, all: false });
    assert_eq!(sessions(&shown(&state)), SHOWN_SESSIONS);
}

#[test]
fn a_renamed_pane_is_renamed_where_it_is_listed() {
    let card = CardId::new();
    let mut state = State::default();
    let row = (ProjectId::new(), WorktreeId::new());
    state.set_agents(Agents::from([(
        row,
        vec![Agent {
            card,
            title: "New chat".into(),
            provider: None,
            state: AgentState::Agent(Standing::Idle),
            channel: None,
            last_used: None,
            position: 0,
        }],
    )]));
    state.retitle(|listed| (listed == card).then(|| "Fix the flaky test".to_owned()));
    assert_eq!(state.agents()[&row][0].title, "Fix the flaky test");
}

#[test]
fn the_current_checkout_is_the_last_listed_pane_the_user_was_in() {
    let agent = |card| Agent {
        card,
        title: "pane".into(),
        provider: None,
        state: AgentState::Shell,
        channel: None,
        last_used: None,
        position: 0,
    };
    let (older, newer, unlisted) = (CardId::new(), CardId::new(), CardId::new());
    let (main, feature) = (
        (ProjectId::new(), WorktreeId::new()),
        (ProjectId::new(), WorktreeId::new()),
    );
    let mut state = State::default();
    state.set_agents(Agents::from([
        (main, vec![agent(older)]),
        (feature, vec![agent(newer)]),
    ]));
    // The view's own pane, focused now, lists nowhere and is passed over.
    assert_eq!(state.current([unlisted, newer, older]), Some(feature));
    assert_eq!(state.current([older, newer]), Some(main));
    assert_eq!(state.current([unlisted]), None);
}

#[test]
fn an_unchanged_model_is_not_listed_again_and_a_closed_row_closes_its_menu() {
    let mut projects = vec![project(
        "cagents",
        vec![
            worktree("/src/cagents", "main", 0),
            worktree("/src/cagents-fix", "fix", 1),
        ],
    )];
    let fix = projects[0].worktrees[1].id;
    let id = projects[0].id;
    let mut state = State::default();
    state.refresh(1, &projects);
    drop(state.update(Action::Menu(Some(Menu::Worktree(id, fix)))));

    // The same revision means the same projects, so nothing is listed.
    projects[0].worktrees.pop();
    state.refresh(1, &projects);
    assert_eq!(state.entries.len(), 3);
    assert_eq!(state.menu, Some(Menu::Worktree(id, fix)));

    state.refresh(2, &projects);
    assert_eq!(worktree_labels(&state, &projects), ["# cagents", "main"]);
    assert_eq!(state.menu, None, "the deleted worktree's menu closed");
}

/// A press in a row's menu blurs the filter's field, which must not
/// close the menu under it; opening or typing in the filter does.
#[test]
fn leaving_the_filter_keeps_a_rows_menu_open() {
    let projects = vec![project(
        "cagents",
        vec![
            worktree("/src/cagents", "main", 0),
            worktree("/src/cagents-fix", "fix", 1),
        ],
    )];
    let menu = Menu::Worktree(projects[0].id, projects[0].worktrees[1].id);
    let mut state = State::default();
    state.refresh(1, &projects);
    drop(state.update(Action::Filter(SearchEvent::Open)));
    drop(state.update(Action::Filter(SearchEvent::Input("fix".into()))));
    drop(state.update(Action::Menu(Some(menu))));
    drop(state.update(Action::Filter(SearchEvent::Left)));
    assert_eq!(state.menu, Some(menu));
    drop(state.update(Action::Filter(SearchEvent::Open)));
    assert_eq!(state.menu, None);
    drop(state.update(Action::Menu(Some(menu))));
    drop(state.update(Action::Filter(SearchEvent::Input("fi".into()))));
    assert_eq!(state.menu, None);
}

/// The accessible names a project's header publishes, in tree order.
fn heading_names(project: &SidebarProject) -> Vec<String> {
    let state = State::default();
    let view = View {
        state: &state,
        projects: std::slice::from_ref(project),
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &crate::settings::KeyboardShortcuts::default(),
    };
    names(view.project_heading(project, true))
}

/// The accessible names an element publishes, in tree order.
fn names(element: Element<'_, Action>) -> Vec<String> {
    controls(element)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// The accessible names an element publishes, in tree order, and whether each
/// is greyed.
fn controls(mut element: Element<'_, Action>) -> Vec<(String, bool)> {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(800.0, 400.0)),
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
            Some((node.label()?.to_owned(), node.is_disabled()))
        })
        .collect()
}

/// A project on GitHub keeps its way to a pull request while GitHub's tool is
/// missing or signed out: greyed, with the reason. One already known opens.
#[test]
fn a_refused_pull_request_says_why_unless_it_is_known() {
    let mut cagents = project("cagents", vec![worktree("/src/cagents", "feature", 0)]);
    let item = |project: &SidebarProject, device| {
        let state = State::default();
        let view = View {
            state: &state,
            projects: std::slice::from_ref(project),
            editors: &[],
            device,
            current: None,
            focused: true,
            modal_open: false,
            shortcuts: &crate::settings::KeyboardShortcuts::default(),
        };
        view.pull_request_item(project, &project.worktrees[0])
            .and_then(|item| controls(item).into_iter().next())
    };
    let create = "Create pull request…";
    assert_eq!(item(&cagents, None), None, "not before GitHub answers");

    cagents.github_refusal = Some("Sign in with gh auth login");
    assert_eq!(
        item(&cagents, None),
        Some((format!("{create}. Sign in with gh auth login"), true))
    );
    assert_eq!(
        item(&cagents, Some("amd")),
        Some((
            format!("{create}. On amd: Sign in with gh auth login"),
            true
        ))
    );

    let known = crate::sidebar::SidebarPullRequest::new(
        cagents.id,
        31,
        "Change 31".into(),
        "https://github.com/acme/cagents/pull/31".parse().unwrap(),
        "feature".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Pending,
    );
    cagents.worktrees[0].set_pull_request(known);
    assert_eq!(
        item(&cagents, None),
        Some(("Open pull request".to_owned(), false))
    );

    cagents.worktrees[0].clear_pull_request();
    cagents.github_refusal = None;
    cagents.github_ready = true;
    assert_eq!(item(&cagents, None), Some((create.to_owned(), false)));
}

/// An unborn branch in the worktrees popover cannot start a new worktree yet;
/// its grey reason stays "Commit something first" even when a remote exists
/// because fetching does not give an unborn `HEAD` branch a commit.
#[test]
fn an_unborn_branch_in_worktrees_popover_says_commit_something_first() {
    let mut cagents = project("cagents", vec![worktree("/src/cagents", "main", 0)]);
    let item = |project: &SidebarProject| {
        controls(View::new_worktree_from_branch_item(
            project,
            &project.worktrees[0],
        ))
        .into_iter()
        .next()
    };
    let title = "New worktree from this branch…";
    assert_eq!(item(&cagents), Some((title.to_owned(), false)));

    cagents.worktrees[0].unborn = true;
    assert_eq!(
        item(&cagents),
        Some((format!("{title}. Commit something first"), true))
    );

    cagents.github_ready = true;
    assert_eq!(
        item(&cagents),
        Some((format!("{title}. Commit something first"), true))
    );

    cagents.worktrees[0].unborn = false;
    assert_eq!(item(&cagents), Some((title.to_owned(), false)));
}

/// The pane is where a project's pull requests are listed from: a GitHub
/// project offers them, and one GitHub cannot answer for, or whose folder
/// cannot be read, does not.
#[test]
fn a_github_projects_heading_opens_its_pull_requests() {
    let lists = |project: &SidebarProject| {
        heading_names(project)
            .iter()
            .any(|name| name == "Pull requests in cagents")
    };
    let mut cagents = project("cagents", vec![worktree("/src/cagents", "main", 0)]);
    assert!(!lists(&cagents), "not before GitHub answers");
    cagents.github_ready = true;
    assert!(lists(&cagents), "{:?}", heading_names(&cagents));
    cagents.unreachable = Some("Missing folder".into());
    assert!(!lists(&cagents), "not for a folder that cannot be read");
}

/// The way to a project's pull requests counts the ones that need the
/// user's review, which nothing else shows while checkouts are hidden.
#[test]
fn a_projects_pull_requests_count_the_reviews_it_waits_for() {
    let mut cagents = project("cagents", vec![worktree("/src/cagents", "main", 0)]);
    cagents.github_ready = true;
    let mut requested = crate::sidebar::SidebarPullRequest::new(
        cagents.id,
        31,
        "Change 31".into(),
        "https://github.com/acme/cagents/pull/31".parse().unwrap(),
        "change-31".into(),
        None,
        false,
        crate::sidebar::CheckStatus::Pending,
    );
    requested.needs_review = true;
    let mut other = requested.clone();
    other.number = 32;
    other.needs_review = false;
    cagents.replace_pull_requests(vec![requested, other]);
    let names = heading_names(&cagents);
    assert!(
        names.contains(&"Pull requests in cagents, 1 needs your review".to_owned()),
        "{names:?}"
    );
    cagents.replace_pull_requests(Vec::new());
    assert!(heading_names(&cagents).contains(&"Pull requests in cagents".to_owned()));
}

/// A folder has no checkouts, so its root is a row of its own, pressed
/// to open it and listing the panes working there; a folder that cannot
/// be read says why instead.
#[test]
fn a_folder_projects_root_is_a_row_that_opens_it() {
    let mut notes = project("notes", vec![]).with_kind(ProjectKind::Folder);
    let mut state = State::default();
    let projects = vec![notes.clone()];
    state.refresh(1, &projects);
    assert_eq!(worktree_labels(&state, &projects), ["# notes", "folder"]);

    let key = notes.folder_key().unwrap();
    let card = CardId::new();
    state.set_agents(Agents::from([(
        (key.project_id, key.worktree_id),
        vec![Agent {
            card,
            title: "Draft the release notes".into(),
            provider: None,
            state: AgentState::Shell,
            channel: None,
            last_used: None,
            position: 0,
        }],
    )]));
    let view = View {
        state: &state,
        projects: &projects,
        editors: &[],
        device: None,
        current: Some((key.project_id, key.worktree_id)),
        focused: true,
        modal_open: false,
        shortcuts: &crate::settings::KeyboardShortcuts::default(),
    };
    let row = names(view.folder(&projects[0]));
    assert_eq!(
        row.first().map(String::as_str),
        Some("Open notes, project folder, current, 1 pane open in it"),
        "{row:?}"
    );
    assert!(
        row.iter()
            .any(|name| name.contains("Draft the release notes")),
        "{row:?}"
    );

    notes.unreachable = Some("Missing folder".into());
    let projects = vec![notes];
    state.refresh(2, &projects);
    assert_eq!(worktree_labels(&state, &projects), ["# notes", "note"]);
}

/// A Git project that could not be read says why over the checkouts it last
/// listed, which stay as the way to the panes in them. Neither it nor they
/// offer what needs the folder (#1114).
#[test]
fn an_unreadable_project_says_why_over_its_checkouts_and_offers_only_what_can_work() {
    let mut cagents = project(
        "cagents",
        vec![
            worktree("/src/cagents", "main", 0),
            worktree("/src/topic", "topic", 1),
        ],
    );
    cagents.github_ready = true;
    let offered = |project: &SidebarProject| {
        let state = State {
            steward_queue: true,
            ..State::default()
        };
        let view = View {
            state: &state,
            projects: std::slice::from_ref(project),
            editors: &[],
            device: None,
            current: None,
            focused: true,
            modal_open: false,
            shortcuts: &crate::settings::KeyboardShortcuts::default(),
        };
        // A button's own name, not the words drawn in it.
        let items = |items: Vec<Element<'_, Action>>| -> Vec<String> {
            items
                .into_iter()
                .filter_map(|item| names(item).into_iter().next())
                .collect()
        };
        (
            items(view.project_items(project)),
            items(view.worktree_items(project, &project.worktrees[1], false)),
            names(view.worktree(project, &project.worktrees[1])),
        )
    };
    let (project_items, worktree_items, row) = offered(&cagents);
    assert!(project_items.contains(&"Show in file manager".to_owned()));
    for item in ["New terminal here", "Delete worktree…"] {
        assert!(worktree_items.contains(&item.to_owned()), "{item}");
    }
    assert_eq!(row.first().map(String::as_str), Some("Open topic"));
    assert!(heading_names(&cagents).contains(&"New worktree…".to_owned()));

    cagents.unreachable = Some("No folder found at /src/cagents".into());
    let (project_items, worktree_items, row) = offered(&cagents);
    assert_eq!(project_items, ["Copy path", "Remove project…"]);
    assert_eq!(worktree_items, ["Open", "Copy branch", "Copy path"]);
    assert_eq!(
        row.first().map(String::as_str),
        Some("Open topic, unavailable")
    );
    assert!(!heading_names(&cagents).contains(&"New worktree…".to_owned()));

    let projects = [cagents];
    let mut state = State::default();
    state.refresh(1, &projects);
    assert_eq!(
        worktree_labels(&state, &projects),
        ["# cagents", "note", "main", "topic"]
    );
}

/// Escape returns the keyboard to what opened a row's menu: its actions
/// control, or the row a right click opened it on.
#[test]
fn dismissing_a_row_menu_returns_to_what_opened_it() {
    let projects = vec![project(
        "cagents",
        vec![worktree("/src/cagents", "main", 0)],
    )];
    let menu = Menu::Worktree(projects[0].id, projects[0].worktrees[0].id);
    let mut state = State::default();
    state.refresh(1, &projects);
    for (open, role) in [
        (Action::Menu(Some(menu)), "actions"),
        (Action::RowMenu(menu), "open"),
    ] {
        drop(state.update(open));
        let opener = state.menu_opener(menu);
        assert_eq!(opener, menu.control_id(role));
        assert!(matches!(
            state.update(Action::Dismiss(opener.clone())),
            Some(Effect::ReturnFocus(to)) if to == opener
        ));
        assert_eq!(state.menu, None);
        assert!(
            state.update(Action::Dismiss(opener)).is_none(),
            "nothing open, nothing to return from"
        );
    }
}

/// The pull request filter's menu is one of the pane's menus: Escape closes
/// it, it stays while the projects under it change, and opening another menu
/// or the text filter takes over from it.
#[test]
fn escape_closes_the_pull_request_filters_menu_which_outlives_a_new_listing() {
    let mut projects = vec![project(
        "cagents",
        vec![
            worktree("/src/cagents", "main", 0),
            worktree("/src/cagents-fix", "fix", 1),
        ],
    )];
    let row = Menu::Worktree(projects[0].id, projects[0].worktrees[0].id);
    let mut state = State::default();
    state.refresh(1, &projects);

    drop(state.update(Action::Menu(Some(Menu::PullRequests))));
    projects[0].worktrees.pop();
    state.refresh(2, &projects);
    assert_eq!(
        state.menu,
        Some(Menu::PullRequests),
        "a new listing leaves it open"
    );
    let opener = widget::Id::new(PULL_REQUESTS_CONTROL_ID);
    assert!(matches!(
        state.update(Action::Dismiss(opener.clone())),
        Some(Effect::ReturnFocus(to)) if to == opener
    ));
    assert_eq!(state.menu, None);

    for (takes_over, menu) in [
        (Action::Menu(Some(row)), Some(row)),
        (Action::RowMenu(row), Some(row)),
        (Action::Filter(SearchEvent::Open), None),
        (Action::PullRequests(PullRequestFilter::With), None),
    ] {
        drop(state.update(Action::Menu(Some(Menu::PullRequests))));
        drop(state.update(takes_over));
        assert_eq!(state.menu, menu);
    }
}

/// A folder project's row has its own actions control, as a checkout's row
/// does, so the keyboard reaches its menu from the row. Its menu and the
/// heading's are apart: opening either opens only that one, and Escape
/// returns to the control it was opened from.
#[test]
fn a_folder_projects_row_opens_its_own_actions() {
    let projects = vec![project("notes", vec![]).with_kind(ProjectKind::Folder)];
    let id = projects[0].id;
    let mut state = State::default();
    state.refresh(1, &projects);
    let shown = |state: &State| {
        let view = View {
            state,
            projects: &projects,
            editors: &[],
            device: None,
            current: None,
            focused: true,
            modal_open: false,
            shortcuts: &crate::settings::KeyboardShortcuts::default(),
        };
        (
            names(view.project_heading(&projects[0], true)),
            names(view.folder(&projects[0])),
        )
    };
    let (heading, row) = shown(&state);
    assert!(heading.contains(&"notes actions".to_owned()), "{heading:?}");
    assert!(
        row.contains(&"notes project folder actions".to_owned()),
        "{row:?}"
    );

    for (revision, open, role) in [
        (2, Action::Menu(Some(Menu::Folder(id))), "actions"),
        (3, Action::RowMenu(Menu::Folder(id)), "open"),
    ] {
        drop(state.update(open));
        state.refresh(revision, &projects);
        assert_eq!(
            state.menu,
            Some(Menu::Folder(id)),
            "a listed row keeps its menu"
        );
        assert_eq!(
            state.menu_opener(Menu::Folder(id)),
            Menu::Folder(id).control_id(role)
        );
    }
    assert_ne!(
        Menu::Folder(id).control_id("actions"),
        Menu::Project(id).control_id("actions"),
        "focus can tell the two controls apart"
    );

    let mut missing = projects.clone();
    missing[0].unreachable = Some("Missing folder".into());
    state.refresh(4, &missing);
    assert_eq!(state.menu, None, "the row's menu closes with the row");
}

/// A row that says why its worktree is still there reports it after a moment
/// in the focused pane, so that the status bar stops saying it too. In a pane
/// that isn't focused, or under a dialog, it reports nothing until it is.
#[test]
fn a_row_reports_that_it_has_shown_why_its_worktree_is_still_there() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse, window};

    let mut kept = worktree("/src/repo/old", "old", 1);
    kept.deletion = Some(RowDeletion::Failed {
        reason: "It changed.".into(),
        can_keep: true,
        review: true,
    });
    let id = kept.id;
    let projects = vec![project(
        "repo",
        vec![worktree("/src/repo", "main", 0), kept],
    )];
    let mut state = State::default();
    state.refresh(1, &projects);
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Cache::new();
    // The same widget tree, as the pane gains focus and a dialog opens over
    // it and goes.
    let start = std::time::Instant::now();
    for (step, (focused, modal_open)) in [
        (false, false),
        (true, false),
        (true, true),
        (false, false),
        (true, false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut ui = UserInterface::build(
            state.view(&projects, &[], None, None, modal_open, focused, &shortcuts),
            Size::new(800.0, 600.0),
            cache,
            &mut renderer,
        );
        let mut frame = |seconds: u64| {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    start + std::time::Duration::from_secs(10 * step as u64 + seconds),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages.iter().any(
                |message| matches!(message, Action::DeletionReasonShown(shown) if *shown == id),
            )
        };
        assert!(!frame(0), "step {step}: not before a moment");
        assert_eq!(frame(1), focused && !modal_open, "step {step}");
        cache = ui.into_cache();
    }
}

/// A creation that made nothing reports the same once its reason can be read,
/// and one still under way reports nothing.
#[test]
fn a_row_reports_that_it_has_shown_why_its_worktree_was_not_created() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size, mouse, window};

    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    for (phase, focused, reported) in [
        (WorktreeOperationPhase::Failed, true, true),
        (WorktreeOperationPhase::Failed, false, false),
        (WorktreeOperationPhase::Working, true, false),
    ] {
        let id = crate::model::OperationId::new();
        let mut repo = project("repo", vec![worktree("/src/repo", "main", 0)]);
        repo.operations.push(WorktreeOperationRow {
            id,
            label: "feature/one".into(),
            detail: "The disk is full.".into(),
            phase,
            cancellable: false,
            reopenable: true,
        });
        let projects = vec![repo];
        let mut state = State::default();
        state.refresh(1, &projects);
        let mut ui = UserInterface::build(
            state.view(&projects, &[], None, None, false, focused, &shortcuts),
            Size::new(800.0, 600.0),
            Cache::new(),
            &mut renderer,
        );
        let start = std::time::Instant::now();
        let mut shown = false;
        for seconds in 0..=1 {
            let mut messages = Vec::new();
            let _ = ui.update(
                &[Event::Window(window::Event::RedrawRequested(
                    start + std::time::Duration::from_secs(seconds),
                ))],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            shown |= messages.iter().any(
                |message| matches!(message, Action::CreationReasonShown(shown) if *shown == id),
            );
        }
        assert_eq!(shown, reported, "{phase:?}, focused: {focused}");
    }
}

/// The Menu key opens the menu of the checkout or folder that has the
/// keyboard, and puts the keyboard in it.
#[test]
fn the_menu_key_opens_the_menu_of_the_focused_row() {
    use crate::ui_controls::accessibility_probe;
    let projects = vec![
        project("cagents", vec![worktree("/src/cagents", "main", 0)]),
        project("notes", vec![]).with_kind(ProjectKind::Folder),
    ];
    let checkout = Menu::Worktree(projects[0].id, projects[0].worktrees[0].id);
    let folder = Menu::Folder(projects[1].id);
    let mut state = State::default();
    state.refresh(1, &projects);
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = |modal_open| View {
        state: &state,
        projects: &projects,
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open,
        shortcuts: &shortcuts,
    };
    let rows = |modal_open| {
        let view = view(modal_open);
        [
            (
                view.worktree(&projects[0], &projects[0].worktrees[0]),
                checkout,
            ),
            (view.folder(&projects[1]), folder),
        ]
    };
    for (row, menu) in rows(false) {
        let published = accessibility_probe::press_menu_key(row, menu.control_id("open"));
        assert!(
            matches!(published[..], [Action::RowMenu(opened)] if opened == menu),
            "{published:?}"
        );
    }
    for (row, menu) in rows(true) {
        assert!(accessibility_probe::press_menu_key(row, menu.control_id("open")).is_empty());
    }
    let scope = crate::ui_controls::popover_scope(&checkout.control_id("open"));
    assert!(matches!(
        state.update(Action::RowMenu(checkout)),
        Some(Effect::EnterMenu(entered)) if entered == scope
    ));
}

/// A row that goes while its menu is open leaves the keyboard to the row
/// beneath it, or to the one above where it was its project's last.
#[test]
fn a_row_that_goes_with_its_menu_open_leaves_the_keyboard_beside_it() {
    let mut projects = vec![
        project(
            "cagents",
            vec![
                worktree("/src/cagents", "main", 0),
                worktree("/src/newer", "newer", 2),
                worktree("/src/older", "older", 1),
            ],
        ),
        project("other", vec![worktree("/src/other", "main", 0)]),
    ];
    let row = |projects: &[SidebarProject], project: usize, worktree: usize| {
        Menu::Worktree(
            projects[project].id,
            projects[project].worktrees[worktree].id,
        )
    };
    let [main, newer, older] = [0, 1, 2].map(|worktree| row(&projects, 0, worktree));
    let other = Menu::Project(projects[1].id);
    let mut state = State::default();
    assert_eq!(state.refresh(1, &projects), None);

    drop(state.update(Action::RowMenu(newer)));
    projects[0].worktrees.remove(1);
    assert_eq!(state.refresh(2, &projects), Some(older.row_id()));
    assert_eq!(state.menu, None);

    drop(state.update(Action::RowMenu(older)));
    projects[0].worktrees.remove(1);
    assert_eq!(state.refresh(3, &projects), Some(main.row_id()));

    // Its whole project gone, the next one's heading has only its actions.
    drop(state.update(Action::RowMenu(main)));
    projects.remove(0);
    assert_eq!(
        state.refresh(4, &projects),
        Some(other.control_id("actions"))
    );

    // With no menu open, the keyboard is nobody's here to move.
    projects.clear();
    assert_eq!(state.refresh(5, &projects), None);
}

#[test]
fn a_worktree_with_only_untracked_files_shows_dirty_icon_and_label() {
    let mut dirty = worktree("/src/feat-auth-middleware", "feat/auth-middleware", 1);
    dirty.apply_status(&crate::repository::StatusSnapshot {
        dirty: crate::repository::DirtyState {
            untracked: 1,
            ..Default::default()
        },
        ..Default::default()
    });
    let mut clean = worktree("/src/widgets", "main", 0);
    clean.apply_status(&crate::repository::StatusSnapshot::default());

    let repo = project("widgets", vec![clean, dirty]);
    let feature_key = (repo.id, repo.worktrees[1].id);
    let projects = vec![repo];
    let mut state = State::default();
    state.refresh(1, &projects);
    state.set_agents(Agents::from([(
        feature_key,
        vec![Agent {
            card: CardId::new(),
            title: "auth".into(),
            provider: None,
            state: AgentState::Shell,
            channel: None,
            last_used: Some(0),
            position: 0,
        }],
    )]));
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = View {
        state: &state,
        projects: &projects,
        editors: &[],
        device: None,
        current: Some(feature_key),
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };

    let clean_names = names(view.worktree(&projects[0], &projects[0].worktrees[0]));
    assert!(
        !clean_names.iter().any(|name| name.contains("uncommitted")),
        "clean worktree should not show dirty icon: {clean_names:?}"
    );
    assert!(
        clean_names
            .iter()
            .any(|name| name == "Open main, main checkout"),
        "{clean_names:?}"
    );

    let dirty_names = names(view.worktree(&projects[0], &projects[0].worktrees[1]));
    assert!(
        dirty_names
            .iter()
            .any(|name| name == "1 uncommitted change"),
        "untracked-only worktree should render the dirty icon: {dirty_names:?}"
    );
    assert!(
        dirty_names
            .iter()
            .any(|name| name == "Open feat/auth-middleware, current, 1 change, 1 pane open in it"),
        "untracked-only worktree row label should include change count: {dirty_names:?}"
    );
}

#[test]
fn worktree_path_label_hides_standard_locations_and_highlights_custom_ones() {
    let primary = worktree("/src/acme-api", "main", 0);
    let standard = worktree("/src/acme-api/.worktrees/feat-search", "feat-search", 1);
    let nested_slashed = worktree("/src/acme-api/.worktrees/fix/cache-key", "fix/cache-key", 2);
    let slugged = worktree("/src/acme-api/.worktrees/fix-cache-key", "fix/cache-key", 3);
    let custom_inside = worktree("/src/acme-api/.worktrees/cache-key", "fix/cache-key", 4);
    let external = worktree("/scratch/acme-hotfix", "hotfix/login", 5);
    let repo = project(
        "acme-api",
        vec![
            primary,
            standard,
            nested_slashed,
            slugged,
            custom_inside,
            external,
        ],
    );

    assert_eq!(worktree_path_label(&repo, &repo.worktrees[0]), None);
    assert_eq!(worktree_path_label(&repo, &repo.worktrees[1]), None);
    assert_eq!(worktree_path_label(&repo, &repo.worktrees[2]), None);
    assert_eq!(worktree_path_label(&repo, &repo.worktrees[3]), None);
    assert_eq!(
        worktree_path_label(&repo, &repo.worktrees[4]).as_deref(),
        Some(".worktrees/cache-key")
    );
    assert_eq!(
        worktree_path_label(&repo, &repo.worktrees[5]).as_deref(),
        Some("/scratch/acme-hotfix")
    );
}

#[test]
fn a_detached_worktree_explains_why_create_pull_request_is_disabled() {
    let mut wt = worktree("/src/cagents/.worktrees/exp", "a1b2c3d", 0);
    wt.detached = true;
    wt.branch = None;
    let mut repo = project("cagents", vec![wt]);
    repo.github_ready = true;
    let state = State::default();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = View {
        state: &state,
        projects: std::slice::from_ref(&repo),
        editors: &[],
        device: None,
        current: None,
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };
    let item = view
        .pull_request_item(&repo, &repo.worktrees[0])
        .expect("GitHub-ready project offers pull request item");
    assert_eq!(
        controls(item).into_iter().next(),
        Some((
            "Create pull request…. Detached HEAD has no branch".to_owned(),
            true
        ))
    );
}

#[test]
fn long_branch_name_keeps_trailing_facts_and_menu_inside_narrow_row() {
    let long_branch =
        "fix/auth-token-refresh-race-on-reconnect-with-concurrent-daemon-restart-handoff";
    let mut wt = worktree(
        &format!("/src/acme-api/.worktrees/{long_branch}"),
        long_branch,
        1,
    );
    wt.apply_status(&crate::repository::StatusSnapshot {
        dirty: crate::repository::DirtyState {
            unstaged: 2,
            ..Default::default()
        },
        ..Default::default()
    });
    let repo = project("acme-api", vec![worktree("/src/acme-api", "main", 0), wt]);
    let state = State::default();
    let shortcuts = crate::settings::KeyboardShortcuts::default();
    let view = View {
        state: &state,
        projects: std::slice::from_ref(&repo),
        editors: &[],
        device: None,
        current: Some((repo.id, repo.worktrees[1].id)),
        focused: true,
        modal_open: false,
        shortcuts: &shortcuts,
    };
    let action_name = format!("{long_branch} actions");
    let control_rect = |width: f32, target: &str| {
        crate::ui_controls::accessibility_probe::control_bounds(
            view.worktree(&repo, &repo.worktrees[1]),
            width,
        )
        .into_iter()
        .find(|(name, _)| name == target)
        .unwrap_or_else(|| panic!("missing {target:?} at width {width}"))
        .1
    };
    let wide_actions = control_rect(1200.0, &action_name);
    for width in [900.0, 420.0, 320.0] {
        let narrow_actions = control_rect(width, &action_name);
        assert!(
            narrow_actions.x >= 0.0 && narrow_actions.x + narrow_actions.width <= width + 0.5,
            "{width}: actions button left row bounds: {narrow_actions:?}"
        );
        assert!(
            (narrow_actions.width - wide_actions.width).abs() < 0.5,
            "{width}: actions button was cut to {narrow_actions:?} from {wide_actions:?}"
        );
    }
}
